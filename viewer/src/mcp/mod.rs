use std::{
    cell::RefCell,
    collections::HashMap,
    num::{NonZeroU32, NonZeroUsize},
    str::FromStr,
    time::Duration,
};

use base64::{Engine, prelude::BASE64_STANDARD};
use crate::schema::Schema as ExdSchema;
use crate::{
    assets::SearchMode,
    backend::Backend,
    excel::{
        base::BaseSheet,
        provider::{ExcelProvider, ExcelSheet},
    },
    github::GithubApi,
    schema::{provider::SchemaProvider, web::WebProvider},
    settings::{BackendConfig, GithubSchemaLocation, SchemaLocation},
    sheet::{
        CellValue, CompiledFilterInput, ComplexFilter, FilterInput, GlobalContext, MatchOptions,
        SchemaColumn, SchemaColumnMeta, TableContext,
    },
    utils::IconManager,
};
use futures_util::{StreamExt, stream};
use handler::McpHandler;
use image::{ImageFormat, RgbaImage};
use ironworks::excel::Language;
use lru::LruCache;
use tokio::sync::{mpsc, oneshot};

mod assets;
mod export;
mod handler;
mod icons;
mod render;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ColumnSelector {
    Index(usize),
    Name(String),
}

#[derive(Clone, Copy, Debug, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RowFormat {
    #[default]
    Compact,
    Detailed,
}

#[derive(Clone, Debug)]
pub enum McpRequest {
    ReadAsset {
        path: String,
        offset: usize,
        limit: Option<usize>,
    },
    ReadAssetByHash {
        repository: u8,
        category: u8,
        hash: u64,
        split: bool,
        offset: usize,
        limit: Option<usize>,
    },
    CheckAssetPaths {
        paths: Vec<String>,
    },
    ListAssetPaths {
        api_base: String,
        query: Option<String>,
        include_missing: bool,
        include_unnamed: bool,
        offset: usize,
        limit: usize,
    },
    InspectAsset {
        api_base: String,
        path: String,
        max_items: usize,
        output: Option<String>,
    },
    InspectAssetByHash {
        repository: u8,
        category: u8,
        hash: u64,
        split: bool,
        max_items: usize,
    },
    RenderAsset {
        path: String,
        max_dim: u32,
        text: Option<String>,
        yaw: Option<f32>,
        pitch: Option<f32>,
        distance: Option<f32>,
        zoom: f32,
    },
    ExportAsset {
        api_base: String,
        paths: Vec<String>,
        query: Option<String>,
        match_mode: SearchMode,
        stream: Option<usize>,
        limit: usize,
        output: String,
        max_dim: u32,
    },
    FindUldUsingTexture {
        api_base: String,
        texture_path: String,
        query: Option<String>,
        match_mode: SearchMode,
        offset: usize,
        limit: Option<usize>,
    },
    ListSheets {
        query: Option<String>,
        include_misc: bool,
        offset: usize,
        limit: usize,
    },
    GetSheetSchema {
        name: String,
        include_raw: bool,
    },
    QueryRows {
        name: String,
        filter: Option<String>,
        columns: Option<Vec<ColumnSelector>>,
        offset: usize,
        limit: usize,
        row_offset: usize,
        max_rows: Option<usize>,
        count_total: bool,
        resolve_links: bool,
        matched_columns: bool,
        format: RowFormat,
        language: Language,
    },
    ExportSheet {
        name: String,
        filter: Option<String>,
        columns: Option<Vec<ColumnSelector>>,
        resolve_links: bool,
        limit: Option<usize>,
        output: String,
        language: Language,
    },
    GetRow {
        name: String,
        row_id: u32,
        subrow_id: u16,
        columns: Option<Vec<ColumnSelector>>,
        format: RowFormat,
        language: Language,
    },
    ValidateSchema {
        text: String,
    },
    GetReferencingSheets {
        target_sheet: String,
    },
    ResolveLink {
        name: String,
        row_id: u32,
        subrow_id: u16,
        column: ColumnSelector,
        target_columns: Option<Vec<ColumnSelector>>,
        format: RowFormat,
        language: Language,
    },
    ListIconSets {
        query: Option<String>,
    },
    GetIconSet {
        set: String,
        page_size: usize,
        start_page: usize,
        end_page: Option<usize>,
    },
    GetIcon {
        icon_id: u32,
        hires: bool,
        max_dim: u32,
        language: Language,
    },
}

impl McpRequest {
    fn name(&self) -> &'static str {
        match self {
            Self::ReadAsset { .. } => "read_asset",
            Self::ReadAssetByHash { .. } => "read_asset_by_hash",
            Self::CheckAssetPaths { .. } => "check_asset_paths",
            Self::ListAssetPaths { .. } => "list_asset_paths",
            Self::InspectAsset { .. } => "inspect_asset",
            Self::InspectAssetByHash { .. } => "inspect_asset_by_hash",
            Self::RenderAsset { .. } => "render_asset",
            Self::ExportAsset { .. } => "export_asset",
            Self::FindUldUsingTexture { .. } => "find_uld_using_texture",
            Self::ListSheets { .. } => "list_sheets",
            Self::GetSheetSchema { .. } => "get_sheet_schema",
            Self::QueryRows { .. } => "query_rows",
            Self::ExportSheet { .. } => "export_sheet",
            Self::GetRow { .. } => "get_row",
            Self::ValidateSchema { .. } => "validate_schema",
            Self::GetReferencingSheets { .. } => "get_referencing_sheets",
            Self::ResolveLink { .. } => "resolve_link",
            Self::ListIconSets { .. } => "list_icon_sets",
            Self::GetIconSet { .. } => "get_icon_set",
            Self::GetIcon { .. } => "get_icon",
        }
    }
}

pub enum McpResponse {
    Success(String),
    Error(String),
}

type McpChannel = mpsc::Sender<(McpRequest, oneshot::Sender<McpResponse>)>;

#[derive(Clone)]
struct SchemaSnapshot {
    raw_text: String,
    parsed: ParsedSchema,
}

#[derive(Clone)]
enum ParsedSchema {
    Valid(ExdSchema),
    Invalid(Vec<String>),
}

impl SchemaSnapshot {
    fn validation_errors(&self) -> Vec<String> {
        match &self.parsed {
            ParsedSchema::Valid(_) => Vec::new(),
            ParsedSchema::Invalid(errors) => errors.clone(),
        }
    }

    fn parsed_schema(&self) -> Option<&ExdSchema> {
        match &self.parsed {
            ParsedSchema::Valid(schema) => Some(schema),
            ParsedSchema::Invalid(_) => None,
        }
    }
}

thread_local! {
    static SCHEMA_CACHE: RefCell<Option<LruCache<String, SchemaSnapshot>>> = const { RefCell::new(None) };
    static TABLE_CACHE: RefCell<Option<LruCache<(String, Language), TableContext>>> = const { RefCell::new(None) };
    static SHEET_INDEX: RefCell<Option<Vec<SheetIndexEntry>>> = const { RefCell::new(None) };
    static RELATION_INDEX: RefCell<Option<HashMap<String, Vec<serde_json::Value>>>> = const { RefCell::new(None) };
}

#[derive(Clone)]
struct SheetIndexEntry {
    name: String,
    id: i32,
    lowercase_name: String,
}

fn with_schema_cache<T>(func: impl FnOnce(&mut LruCache<String, SchemaSnapshot>) -> T) -> T {
    SCHEMA_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if cache.is_none() {
            *cache = Some(LruCache::new(NonZeroUsize::new(64).unwrap()));
        }
        func(cache.as_mut().expect("schema cache initialized"))
    })
}

async fn load_schema_snapshot(backend: &Backend, name: &str) -> anyhow::Result<SchemaSnapshot> {
    if let Some(snapshot) = with_schema_cache(|cache| cache.get(name).cloned()) {
        return Ok(snapshot);
    }

    let raw_text = backend.schema().get_schema_text(name).await?;
    let parsed = match ExdSchema::from_str(&raw_text) {
        Ok(Ok(schema)) => ParsedSchema::Valid(schema),
        Ok(Err(errors)) => ParsedSchema::Invalid(
            errors
                .iter()
                .map(|error| format!("{} at {}", error.description, error.location))
                .collect(),
        ),
        Err(error) => ParsedSchema::Invalid(vec![format!("{error}")]),
    };
    let snapshot = SchemaSnapshot { raw_text, parsed };
    with_schema_cache(|cache| {
        cache.put(name.to_owned(), snapshot.clone());
    });
    Ok(snapshot)
}

fn schema_column_type_name(meta: &SchemaColumnMeta) -> &'static str {
    match meta {
        SchemaColumnMeta::Scalar => "Scalar",
        SchemaColumnMeta::Icon => "Icon",
        SchemaColumnMeta::ModelId => "ModelId",
        SchemaColumnMeta::Color => "Color",
        SchemaColumnMeta::Link(_) | SchemaColumnMeta::ConditionalLink { .. } => "Link",
    }
}

fn cell_value_to_json(value: &CellValue) -> serde_json::Value {
    value.to_structured_value()
}

async fn build_table_context(
    backend: &Backend,
    name: &str,
    sheet: BaseSheet,
    lang: Language,
) -> anyhow::Result<TableContext> {
    let key = (name.to_owned(), lang);
    if let Some(table) = TABLE_CACHE.with(|cell| {
        cell.borrow_mut()
            .as_mut()
            .and_then(|cache| cache.get(&key).cloned())
    }) {
        return Ok(table);
    }
    let schema = match load_schema_snapshot(backend, name).await {
        Ok(snapshot) => snapshot.parsed_schema().cloned(),
        Err(_) => None,
    };

    let global = GlobalContext::new(
        egui::Context::default(),
        backend.clone(),
        lang,
        IconManager::new(),
    );
    let table = TableContext::new(global, sheet, schema.as_ref());
    TABLE_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache
            .get_or_insert_with(|| LruCache::new(NonZeroUsize::new(32).unwrap()))
            .put(key, table.clone());
    });
    Ok(table)
}

fn filter_match_options(resolve_links: bool) -> MatchOptions {
    MatchOptions {
        case_insensitive: true,
        use_display_field: resolve_links,
    }
}

fn row_locations(sheet: &impl ExcelSheet) -> Box<dyn Iterator<Item = (u32, Option<u16>)> + '_> {
    if sheet.has_subrows() {
        Box::new(
            sheet
                .get_subrow_ids()
                .map(|(row_id, subrow_id)| (row_id, Some(subrow_id))),
        )
    } else {
        Box::new(sheet.get_row_ids().map(|row_id| (row_id, None)))
    }
}

fn row_location_count(sheet: &impl ExcelSheet) -> usize {
    if sheet.has_subrows() {
        sheet.subrow_count() as usize
    } else {
        sheet.row_count() as usize
    }
}

fn get_row_at(
    sheet: &BaseSheet,
    row_id: u32,
    subrow_id: Option<u16>,
) -> anyhow::Result<crate::excel::provider::ExcelRow<'_>> {
    match subrow_id {
        Some(subrow_id) => sheet.get_subrow(row_id, subrow_id),
        None => sheet.get_row(row_id),
    }
}

async fn filter_row(
    table: &TableContext,
    row_id: u32,
    subrow_id: Option<u16>,
    row: &crate::excel::provider::ExcelRow<'_>,
    filter: &CompiledFilterInput,
    resolve_links: bool,
) -> anyhow::Result<bool> {
    if !resolve_links {
        return table
            .filter_row(row_id, subrow_id, row, filter)
            .map(|result| result.0);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (matched, in_progress) = table.filter_row(row_id, subrow_id, row, filter)?;
        if !in_progress {
            return Ok(matched);
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("解析链接显示字段超时");
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

async fn score_row(
    table: &TableContext,
    row_id: u32,
    subrow_id: Option<u16>,
    row: &crate::excel::provider::ExcelRow<'_>,
    filter: &CompiledFilterInput,
    resolve_links: bool,
) -> anyhow::Result<Option<NonZeroU32>> {
    if !resolve_links {
        return table
            .score_row(row_id, subrow_id, row, filter)
            .map(|result| result.0);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (score, in_progress) = table.score_row(row_id, subrow_id, row, filter)?;
        if !in_progress {
            return Ok(score);
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("解析链接显示字段超时");
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[derive(Clone)]
struct SelectedColumn {
    index: usize,
    schema: crate::sheet::SchemaColumn,
    sheet: crate::sheet::SheetColumnDefinition,
}

fn select_columns(
    table: &TableContext,
    selectors: Option<&[ColumnSelector]>,
) -> anyhow::Result<Vec<SelectedColumn>> {
    let columns = table.columns()?;
    let indices = match selectors {
        None => (0..columns.len()).collect(),
        Some(selectors) => {
            let mut indices = Vec::with_capacity(selectors.len());
            for selector in selectors {
                let index = match selector {
                    ColumnSelector::Index(index) => *index,
                    ColumnSelector::Name(name) => columns
                        .iter()
                        .position(|(schema, _)| schema.name() == name)
                        .ok_or_else(|| anyhow::anyhow!("未找到列 '{name}'"))?,
                };
                if index >= columns.len() {
                    anyhow::bail!("列索引 {index} 越界, 当前表共有 {} 列", columns.len());
                }
                if !indices.contains(&index) {
                    indices.push(index);
                }
            }
            indices
        }
    };

    Ok(indices
        .into_iter()
        .map(|index| {
            let (schema, sheet) = columns[index].clone();
            SelectedColumn {
                index,
                schema,
                sheet,
            }
        })
        .collect())
}

fn columns_to_json(columns: &[SelectedColumn], display_idx: Option<u32>) -> Vec<serde_json::Value> {
    columns
        .iter()
        .map(|column| {
            serde_json::json!({
                "index": column.index,
                "name": column.schema.name(),
                "type": schema_column_type_name(column.schema.meta()),
                "storage": format!("{:?}", column.sheet.kind()),
                "offset": column.sheet.offset(),
                "is_display": display_idx == Some(column.index as u32)
            })
        })
        .collect()
}

fn compact_cell_value(value: &CellValue) -> serde_json::Value {
    match value {
        CellValue::String(_) => serde_json::json!(value.display_text().to_string()),
        CellValue::Integer(value) => serde_json::json!(value),
        CellValue::Float(value) => serde_json::json!(value),
        CellValue::Boolean(value) => serde_json::json!(value),
        CellValue::Icon(value) => serde_json::json!(value),
        CellValue::ModelId(value) => value.either(
            |value| serde_json::json!(value),
            |value| serde_json::json!(value),
        ),
        CellValue::Color(value) => serde_json::json!(u32::from_le_bytes(value.to_array())),
        CellValue::InvalidLink(value) | CellValue::InProgressLink(value) => {
            serde_json::json!(value)
        }
        CellValue::ValidLink {
            sheet_name,
            row_id,
            value,
        } => serde_json::json!({
            "sheet": sheet_name.to_string(),
            "row_id": row_id,
            "display": value.as_ref().map(|value| value.display_text().to_string())
        }),
    }
}

fn read_row_values(
    table: &TableContext,
    row: crate::excel::provider::ExcelRow<'_>,
    columns: &[SelectedColumn],
    format: RowFormat,
) -> anyhow::Result<Vec<serde_json::Value>> {
    columns
        .iter()
        .map(|column| {
            let value = table
                .cell_by_offset(row, column.index as u32)?
                .read(false)?;
            Ok(match format {
                RowFormat::Compact => compact_cell_value(&value),
                RowFormat::Detailed => cell_value_to_json(&value),
            })
        })
        .collect()
}

fn build_row_object(
    table: &TableContext,
    row: crate::excel::provider::ExcelRow<'_>,
    row_id: u32,
    subrow_id: Option<u16>,
    columns: &[SelectedColumn],
    format: RowFormat,
) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
    let mut row_obj = serde_json::Map::new();
    row_obj.insert("row_id".into(), serde_json::json!(row_id));
    row_obj.insert("subrow_id".into(), serde_json::json!(subrow_id));
    row_obj.insert(
        "values".into(),
        serde_json::Value::Array(read_row_values(table, row, columns, format)?),
    );
    Ok(row_obj)
}

fn process_list_sheets(
    backend: &Backend,
    query: Option<&str>,
    include_misc: bool,
    offset: usize,
    limit: usize,
) -> String {
    let lowercase_query = query.map(str::to_ascii_lowercase);
    let page_limit = limit.min(500);
    SHEET_INDEX.with(|cache| {
        let mut cache = cache.borrow_mut();
        let sheets = cache.get_or_insert_with(|| {
            let mut sheets = backend
                .excel()
                .get_entries()
                .iter()
                .map(|(name, id)| SheetIndexEntry {
                    name: name.clone(),
                    id: *id,
                    lowercase_name: name.to_ascii_lowercase(),
                })
                .collect::<Vec<_>>();
            sheets.sort_unstable_by(|a, b| a.lowercase_name.cmp(&b.lowercase_name));
            sheets
        });
        let mut filtered = sheets.iter().filter(|sheet| {
            (include_misc || sheet.id >= 0)
                && lowercase_query
                    .as_ref()
                    .is_none_or(|query| sheet.lowercase_name.contains(query))
        });
        let total = filtered.clone().count();
        let page = filtered
            .by_ref()
            .skip(offset)
            .take(page_limit)
            .map(|sheet| serde_json::json!({"name": sheet.name, "id": sheet.id}))
            .collect::<Vec<_>>();
        serde_json::json!({
            "total": total,
            "offset": offset,
            "limit": page_limit,
            "has_more": offset.saturating_add(page.len()) < total,
            "sheets": page
        })
        .to_string()
    })
}

fn process_validate_filter(expression: &str) -> String {
    use crate::sheet::ComplexFilter;
    use std::str::FromStr;
    match ComplexFilter::from_str(expression) {
        Ok(f) => {
            serde_json::json!({"valid": true, "expression": expression, "ast": format!("{f:?}")})
                .to_string()
        }
        Err(e) => {
            serde_json::json!({"valid": false, "expression": expression, "error": e}).to_string()
        }
    }
}

fn process_validate_schema(text: &str) -> String {
    use crate::schema::Schema;
    match Schema::from_str(text) {
        Ok(Ok(s)) => serde_json::json!({"valid": true, "name": s.name, "field_count": s.fields.len()})
            .to_string(),
        Ok(Err(e)) => serde_json::json!({"valid": false, "errors": e.iter().map(|e| format!("{} at {}", e.description, e.location)).collect::<Vec<_>>()})
            .to_string(),
        Err(e) => serde_json::json!({"valid": false, "error": format!("{e}")}).to_string(),
    }
}

async fn process_get_sheet_schema(
    backend: &Backend,
    name: &str,
    include_raw: bool,
) -> McpResponse {
    match load_schema_snapshot(backend, name).await {
        Ok(snapshot) => match snapshot.parsed_schema() {
            Some(schema) => {
                let (expanded_columns, display_column_index) =
                    match SchemaColumn::from_schema(schema) {
                        Ok(columns) => columns,
                        Err(e) => return McpResponse::Error(format!("{e}")),
                    };
                let columns = expanded_columns
                    .iter()
                    .enumerate()
                    .map(|(index, column)| {
                        serde_json::json!({
                            "index": index,
                            "name": column.name(),
                            "type": schema_column_type_name(column.meta()),
                            "comment": column.comment(),
                            "is_display": display_column_index == Some(index as u32)
                        })
                    })
                    .collect::<Vec<_>>();
                let mut result = serde_json::json!({
                    "name": schema.name,
                    "display_field": schema.display_field,
                    "fields": schema.fields,
                    "columns": columns,
                    "relations": schema.relations,
                    "references": schema_references(schema),
                    "field_count": schema.fields.len(),
                    "column_count": columns.len()
                });
                if include_raw {
                    result["raw_yaml"] = serde_json::json!(snapshot.raw_text);
                }
                McpResponse::Success(result.to_string())
            }
            None => McpResponse::Success(
                serde_json::json!({
                    "raw_yaml": snapshot.raw_text,
                    "valid": false,
                    "errors": snapshot.validation_errors()
                })
                .to_string(),
            ),
        },
        Err(e) => McpResponse::Error(format!("{e}")),
    }
}

fn collect_field_references(
    fields: &[crate::schema::Field],
    scope: &str,
    references: &mut Vec<serde_json::Value>,
) {
    for field in fields {
        let field_name = field.name.as_deref().unwrap_or("Unk");
        let path = if scope.is_empty() {
            field_name.to_owned()
        } else {
            format!("{scope}.{field_name}")
        };
        if let Some(targets) = &field.targets {
            references.extend(targets.iter().map(
                |target| serde_json::json!({"field": path, "target": target, "type": "link"}),
            ));
        }
        if let Some(condition) = &field.condition {
            for (value, targets) in &condition.cases {
                references.extend(targets.iter().map(|target| {
                    serde_json::json!({
                        "field": path,
                        "target": target,
                        "type": "conditional_link",
                        "switch": condition.switch,
                        "switch_value": value
                    })
                }));
            }
        }
        if let Some(relations) = &field.relations {
            references.extend(relations.keys().map(
                |target| serde_json::json!({"field": path, "target": target, "type": "relation"}),
            ));
        }
        if let Some(nested) = &field.fields {
            collect_field_references(nested, &path, references);
        }
    }
}

fn schema_references(schema: &ExdSchema) -> Vec<serde_json::Value> {
    let mut references = Vec::new();
    collect_field_references(&schema.fields, "", &mut references);
    if let Some(relations) = &schema.relations {
        references.extend(
            relations
                .keys()
                .map(|target| serde_json::json!({"target": target, "type": "sheet_relation"})),
        );
    }
    references
}

fn extend_referencing_index(
    index: &mut HashMap<String, Vec<serde_json::Value>>,
    sheet_name: &str,
    schema: &ExdSchema,
) {
    for reference in schema_references(schema) {
        let Some(target) = reference["target"].as_str() else {
            continue;
        };
        index
            .entry(target.to_owned())
            .or_default()
            .push(serde_json::json!({"sheet": sheet_name, "reference": reference}));
    }
}

/// Every schema at the configured ref in one response, so the sheets here do not each pay the
/// round trip the server already paid once.
async fn referencing_index_from_bundle(
    api: &GithubApi,
    location: &GithubSchemaLocation,
) -> anyhow::Result<HashMap<String, Vec<serde_json::Value>>> {
    let bundled = WebProvider::fetch_github_schemas(api, location).await?;
    let mut index: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    for (sheet_name, text) in bundled {
        if let Ok(Ok(schema)) = ExdSchema::from_str(&text) {
            extend_referencing_index(&mut index, &sheet_name, &schema);
        }
    }
    Ok(index)
}

async fn referencing_index_from_sheets(
    backend: &Backend,
) -> HashMap<String, Vec<serde_json::Value>> {
    let sheet_names = backend
        .excel()
        .get_entries()
        .iter()
        .filter(|(_, id)| **id >= 0)
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();
    let mut schemas = stream::iter(sheet_names)
        .map(|sheet_name| async move {
            let schema = load_schema_snapshot(backend, &sheet_name)
                .await
                .ok()
                .and_then(|snapshot| snapshot.parsed_schema().cloned());
            (sheet_name, schema)
        })
        .buffer_unordered(16);
    let mut index: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    while let Some((sheet_name, schema)) = schemas.next().await {
        let Some(schema) = schema else {
            continue;
        };
        extend_referencing_index(&mut index, &sheet_name, &schema);
    }
    index
}

async fn build_referencing_index(
    backend: &Backend,
    config: &BackendConfig,
) -> anyhow::Result<HashMap<String, Vec<serde_json::Value>>> {
    match &config.schema {
        SchemaLocation::Github(location) => {
            let api = GithubApi::new(&config.api_url, None);
            referencing_index_from_bundle(&api, location).await
        }
        SchemaLocation::Local(_) | SchemaLocation::Web(_) => {
            Ok(referencing_index_from_sheets(backend).await)
        }
    }
}

async fn process_get_referencing_sheets(
    backend: &Backend,
    config: &BackendConfig,
    target_sheet: &str,
) -> McpResponse {
    if let Some(references) =
        RELATION_INDEX.with(|cache| cache.borrow().as_ref()?.get(target_sheet).cloned())
    {
        return McpResponse::Success(
            serde_json::json!({
                "target_sheet": target_sheet,
                "count": references.len(),
                "references": references
            })
            .to_string(),
        );
    }

    let mut index = match build_referencing_index(backend, config).await {
        Ok(index) => index,
        Err(error) => return McpResponse::Error(format!("{error}")),
    };
    for references in index.values_mut() {
        references.sort_unstable_by(|a, b| a["sheet"].as_str().cmp(&b["sheet"].as_str()));
    }
    let references = index.get(target_sheet).cloned().unwrap_or_default();
    RELATION_INDEX.with(|cache| cache.replace(Some(index)));

    McpResponse::Success(
        serde_json::json!({
            "target_sheet": target_sheet,
            "count": references.len(),
            "references": references
        })
        .to_string(),
    )
}

/// 命中筛选条件的列, 按列索引、列名与它在文件里的存储偏移给出。
fn matched_columns_json(
    table: &TableContext,
    row: &crate::excel::provider::ExcelRow<'_>,
    filter: &CompiledFilterInput,
) -> anyhow::Result<serde_json::Value> {
    let hits = table.matched_columns(row, filter)?;
    let mut columns = Vec::with_capacity(hits.len());
    for offset in hits {
        let Ok((schema, column)) = table.get_column_by_offset(offset as u32) else {
            continue;
        };
        columns.push(serde_json::json!({
            "index": offset,
            "name": schema.name(),
            "storage_offset": column.offset()
        }));
    }
    Ok(serde_json::Value::Array(columns))
}

struct QueryRowsOptions<'a> {
    name: &'a str,
    filter: Option<&'a str>,
    columns: Option<&'a [ColumnSelector]>,
    offset: usize,
    limit: usize,
    row_offset: usize,
    max_rows: Option<usize>,
    count_total: bool,
    resolve_links: bool,
    matched_columns: bool,
    format: RowFormat,
    language: Language,
}

async fn process_query_rows(backend: &Backend, options: QueryRowsOptions<'_>) -> McpResponse {
    let QueryRowsOptions {
        name,
        filter,
        columns: column_selectors,
        offset,
        limit,
        row_offset,
        max_rows,
        count_total,
        resolve_links,
        matched_columns,
        format,
        language: lang,
    } = options;
    let excel = backend.excel();
    let sheet = match excel.get_sheet(name, lang).await {
        Ok(s) => s,
        Err(e) => return McpResponse::Error(format!("{e}")),
    };
    let table_context = match build_table_context(backend, name, sheet.clone(), lang).await {
        Ok(ctx) => ctx,
        Err(e) => return McpResponse::Error(format!("{e}")),
    };
    let columns = match select_columns(&table_context, column_selectors) {
        Ok(columns) => columns,
        Err(e) => return McpResponse::Error(format!("{e}")),
    };
    let total_rows = row_location_count(&sheet);
    let page_limit = limit.min(200);
    let compiled_filter = match filter {
        Some(text) if !text.trim().is_empty() => {
            let parsed = match ComplexFilter::from_str(text) {
                Ok(filter) => FilterInput::Complex(filter),
                Err(e) => {
                    return McpResponse::Error(format!(
                        "筛选表达式无效: {e}。先用 validate_filter 检查语法"
                    ));
                }
            };
            match table_context.compile_filter(&parsed, filter_match_options(resolve_links)) {
                Ok(filter) => Some(filter),
                Err(e) => return McpResponse::Error(format!("{e}")),
            }
        }
        _ => None,
    };

    let mut rows = Vec::with_capacity(page_limit);
    let matched_rows;
    let has_more;
    let mut scanned_rows = 0;

    if let Some(compiled_filter) = compiled_filter.as_ref() {
        let fuzzy = compiled_filter.input().is_some_and(|input| input.has_fuzzy);
        if fuzzy {
            let mut matched = Vec::new();
            for (sequence, (row_id, subrow_id)) in row_locations(&sheet)
                .skip(row_offset)
                .take(max_rows.unwrap_or(usize::MAX))
                .enumerate()
            {
                if sequence % 256 == 0 {
                    tokio::task::yield_now().await;
                }
                scanned_rows += 1;
                let row = match get_row_at(&sheet, row_id, subrow_id) {
                    Ok(row) => row,
                    Err(_) => continue,
                };
                let is_match = match filter_row(
                    &table_context,
                    row_id,
                    subrow_id,
                    &row,
                    compiled_filter,
                    resolve_links,
                )
                .await
                {
                    Ok(result) => result,
                    Err(e) => return McpResponse::Error(format!("{e}")),
                };
                if !is_match {
                    continue;
                }
                let score = match score_row(
                    &table_context,
                    row_id,
                    subrow_id,
                    &row,
                    compiled_filter,
                    resolve_links,
                )
                .await
                {
                    Ok(score) => score,
                    Err(e) => return McpResponse::Error(format!("{e}")),
                };
                matched.push((sequence, row_id, subrow_id, score));
            }
            matched.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
            matched_rows = Some(matched.len());
            has_more = offset.saturating_add(page_limit) < matched.len();
            for (sequence, row_id, subrow_id, score) in
                matched.into_iter().skip(offset).take(page_limit)
            {
                let row = match get_row_at(&sheet, row_id, subrow_id) {
                    Ok(row) => row,
                    Err(_) => continue,
                };
                let mut row_obj = match build_row_object(
                    &table_context,
                    row,
                    row_id,
                    subrow_id,
                    &columns,
                    format,
                ) {
                    Ok(row) => row,
                    Err(e) => return McpResponse::Error(format!("{e}")),
                };
                row_obj.insert("row_index".into(), serde_json::json!(sequence));
                if let Some(score) = score {
                    row_obj.insert("match_score".into(), serde_json::json!(score.get()));
                }
                if matched_columns {
                    match matched_columns_json(&table_context, &row, compiled_filter) {
                        Ok(hits) => row_obj.insert("matched_columns".into(), hits),
                        Err(e) => return McpResponse::Error(format!("{e}")),
                    };
                }
                rows.push(serde_json::Value::Object(row_obj));
            }
        } else {
            let mut match_count = 0;
            let mut found_more = false;
            for (sequence, (row_id, subrow_id)) in row_locations(&sheet)
                .skip(row_offset)
                .take(max_rows.unwrap_or(usize::MAX))
                .enumerate()
            {
                if sequence % 256 == 0 {
                    tokio::task::yield_now().await;
                }
                scanned_rows += 1;
                let row = match get_row_at(&sheet, row_id, subrow_id) {
                    Ok(row) => row,
                    Err(_) => continue,
                };
                let is_match = match filter_row(
                    &table_context,
                    row_id,
                    subrow_id,
                    &row,
                    compiled_filter,
                    resolve_links,
                )
                .await
                {
                    Ok(result) => result,
                    Err(e) => return McpResponse::Error(format!("{e}")),
                };
                if !is_match {
                    continue;
                }
                if match_count >= offset && rows.len() < page_limit {
                    let mut row_obj = match build_row_object(
                        &table_context,
                        row,
                        row_id,
                        subrow_id,
                        &columns,
                        format,
                    ) {
                        Ok(row) => row,
                        Err(e) => return McpResponse::Error(format!("{e}")),
                    };
                    row_obj.insert("row_index".into(), serde_json::json!(sequence));
                    if matched_columns {
                        match matched_columns_json(&table_context, &row, compiled_filter) {
                            Ok(hits) => {
                                row_obj.insert("matched_columns".into(), hits);
                            }
                            Err(e) => return McpResponse::Error(format!("{e}")),
                        }
                    }
                    rows.push(serde_json::Value::Object(row_obj));
                } else if !count_total && match_count >= offset.saturating_add(page_limit) {
                    found_more = true;
                    break;
                }
                match_count += 1;
            }
            has_more = found_more || offset.saturating_add(page_limit) < match_count;
            matched_rows = (!found_more).then_some(match_count);
        }
    } else {
        matched_rows = Some(total_rows);
        has_more = offset.saturating_add(page_limit) < total_rows;
        for (sequence, (row_id, subrow_id)) in row_locations(&sheet)
            .skip(row_offset)
            .take(max_rows.unwrap_or(usize::MAX))
            .enumerate()
            .skip(offset)
            .take(page_limit)
        {
            scanned_rows += 1;
            let row = match get_row_at(&sheet, row_id, subrow_id) {
                Ok(row) => row,
                Err(_) => continue,
            };
            let mut row_obj =
                match build_row_object(&table_context, row, row_id, subrow_id, &columns, format) {
                    Ok(row_obj) => row_obj,
                    Err(e) => return McpResponse::Error(format!("{e}")),
                };
            row_obj.insert("row_index".into(), serde_json::json!(sequence));
            rows.push(serde_json::Value::Object(row_obj));
        }
    }

    McpResponse::Success(
        serde_json::json!({
            "sheet": name,
            "language": format!("{lang:?}"),
            "filter": filter,
            "offset": offset,
            "limit": page_limit,
            "row_offset": row_offset,
            "max_rows": max_rows,
            "total_rows": total_rows,
            "matched_rows": matched_rows,
            "has_more": has_more,
            "scanned_rows": scanned_rows,
            "format": match format { RowFormat::Compact => "compact", RowFormat::Detailed => "detailed" },
            "columns": columns_to_json(&columns, table_context.display_column_idx()),
            "rows": rows
        })
        .to_string(),
    )
}

async fn process_get_row(
    backend: &Backend,
    name: &str,
    row_id: u32,
    subrow_id: u16,
    column_selectors: Option<&[ColumnSelector]>,
    format: RowFormat,
    lang: Language,
) -> McpResponse {
    let excel = backend.excel();
    let sheet = match excel.get_sheet(name, lang).await {
        Ok(s) => s,
        Err(e) => return McpResponse::Error(format!("{e}")),
    };
    let table_context = match build_table_context(backend, name, sheet.clone(), lang).await {
        Ok(ctx) => ctx,
        Err(e) => return McpResponse::Error(format!("{e}")),
    };

    let columns = match select_columns(&table_context, column_selectors) {
        Ok(columns) => columns,
        Err(e) => return McpResponse::Error(format!("{e}")),
    };
    let row = match sheet.get_subrow(row_id, subrow_id) {
        Ok(r) => r,
        Err(e) => return McpResponse::Error(format!("{e}")),
    };
    let values = match read_row_values(&table_context, row, &columns, format) {
        Ok(values) => values,
        Err(e) => return McpResponse::Error(format!("{e}")),
    };

    McpResponse::Success(
        serde_json::json!({
            "sheet": name,
            "row_id": row_id,
            "subrow_id": subrow_id,
            "column_count": table_context.column_count(),
            "format": match format { RowFormat::Compact => "compact", RowFormat::Detailed => "detailed" },
            "columns": columns_to_json(&columns, table_context.display_column_idx()),
            "values": values
        })
        .to_string(),
    )
}

struct ResolveLinkOptions<'a> {
    name: &'a str,
    row_id: u32,
    subrow_id: u16,
    column: &'a ColumnSelector,
    target_columns: Option<&'a [ColumnSelector]>,
    format: RowFormat,
    language: Language,
}

async fn process_resolve_link(backend: &Backend, options: ResolveLinkOptions<'_>) -> McpResponse {
    let ResolveLinkOptions {
        name,
        row_id,
        subrow_id,
        column: column_selector,
        target_columns: target_column_selectors,
        format,
        language: lang,
    } = options;
    let excel = backend.excel();
    let sheet = match excel.get_sheet(name, lang).await {
        Ok(s) => s,
        Err(e) => return McpResponse::Error(format!("{e}")),
    };
    let table_context = match build_table_context(backend, name, sheet.clone(), lang).await {
        Ok(ctx) => ctx,
        Err(e) => return McpResponse::Error(format!("{e}")),
    };
    let row = match sheet.get_subrow(row_id, subrow_id) {
        Ok(r) => r,
        Err(e) => return McpResponse::Error(format!("{e}")),
    };
    let source_columns =
        match select_columns(&table_context, Some(std::slice::from_ref(column_selector))) {
            Ok(columns) => columns,
            Err(e) => return McpResponse::Error(format!("{e}")),
        };
    let source_column = &source_columns[0];
    let link_value = match table_context
        .cell_by_offset(row, source_column.index as u32)
        .and_then(|cell| cell.read(false))
        .and_then(|value| {
            value
                .coerce_integer()
                .ok_or_else(|| anyhow::anyhow!("链接列无法转换为行 ID"))
        }) {
        Ok(value) => match u32::try_from(value) {
            Ok(value) => value,
            Err(e) => return McpResponse::Error(format!("链接行 ID 无效: {e}")),
        },
        Err(e) => return McpResponse::Error(format!("{e}")),
    };

    let targets = match source_column.schema.meta() {
        SchemaColumnMeta::Link(link) => link.targets().to_vec(),
        SchemaColumnMeta::ConditionalLink { column_idx, links } => {
            let switch_value = match table_context
                .cell_by_offset(row, *column_idx)
                .and_then(|cell| cell.read(false))
                .and_then(|value| {
                    value
                        .coerce_integer()
                        .and_then(|value| i32::try_from(value).ok())
                        .ok_or_else(|| anyhow::anyhow!("条件链接选择值无效"))
                }) {
                Ok(value) => value,
                Err(e) => return McpResponse::Error(format!("{e}")),
            };
            match links.get(&switch_value) {
                Some(link) => link.targets().to_vec(),
                None => {
                    return McpResponse::Error(format!(
                        "条件链接没有选择值 {switch_value} 对应的目标表"
                    ));
                }
            }
        }
        _ => return McpResponse::Error(format!("列 '{}' 不是链接列", source_column.schema.name())),
    };

    for target_name in &targets {
        let target_sheet = match excel.get_sheet(target_name, lang).await {
            Ok(sheet) => sheet,
            Err(_) => continue,
        };
        let target_row = match target_sheet.get_row(link_value) {
            Ok(row) => row,
            Err(_) => continue,
        };
        let target_context =
            match build_table_context(backend, target_name, target_sheet.clone(), lang).await {
                Ok(context) => context,
                Err(e) => return McpResponse::Error(format!("{e}")),
            };
        let target_columns = match select_columns(&target_context, target_column_selectors) {
            Ok(columns) => columns,
            Err(e) => return McpResponse::Error(format!("{e}")),
        };
        let values = match read_row_values(&target_context, target_row, &target_columns, format) {
            Ok(values) => values,
            Err(e) => return McpResponse::Error(format!("{e}")),
        };

        return McpResponse::Success(
            serde_json::json!({
                "source": {
                    "sheet": name,
                    "row_id": row_id,
                    "subrow_id": subrow_id,
                    "column_index": source_column.index,
                    "column_name": source_column.schema.name()
                },
                "link_row_id": link_value,
                "target": {
                    "sheet": target_name,
                    "row_id": link_value,
                    "format": match format { RowFormat::Compact => "compact", RowFormat::Detailed => "detailed" },
                    "columns": columns_to_json(&target_columns, target_context.display_column_idx()),
                    "values": values
                }
            })
            .to_string(),
        );
    }

    McpResponse::Error(format!(
        "目标行 {link_value} 不存在于候选表: {}",
        targets.join(", ")
    ))
}

/// 把画好的位图编成 PNG, 与元数据一起交出去; 图片走 base64, 由工具层拆成一份图像内容。
fn image_response(image: RgbaImage, mut metadata: serde_json::Value) -> McpResponse {
    let mut png = std::io::Cursor::new(Vec::new());
    if let Err(error) = image::DynamicImage::ImageRgba8(image).write_to(&mut png, ImageFormat::Png) {
        return McpResponse::Error(format!("PNG 编码失败: {error}"));
    }
    if let Some(object) = metadata.as_object_mut() {
        object.insert(
            "image_base64".into(),
            serde_json::json!(BASE64_STANDARD.encode(png.into_inner())),
        );
    }
    McpResponse::Success(metadata.to_string())
}

#[allow(clippy::too_many_arguments)]
async fn process_render_asset(
    backend: &Backend,
    path: &str,
    max_dim: u32,
    text: Option<&str>,
    yaw: Option<f32>,
    pitch: Option<f32>,
    distance: Option<f32>,
    zoom: f32,
) -> McpResponse {
    // 观察角度显式给出时才让字体所在的平面转过来, 否则字是正对着看的。
    let tilt = (yaw.is_some() || pitch.is_some())
        .then(|| (yaw.unwrap_or(0.0).to_radians(), pitch.unwrap_or(0.0).to_radians()));
    let options = render::Options {
        max_dim,
        text: text.map(str::to_owned),
        camera: render::Camera {
            yaw: yaw.unwrap_or(0.0).to_radians(),
            pitch: pitch.unwrap_or(8.6).to_radians(),
            distance,
            zoom,
            tilt,
        },
    };
    match render::render(backend, path, &options).await {
        Ok(rendered) => image_response(
            rendered.image,
            serde_json::json!({
                "path": path,
                "viewer": rendered.viewer.label(),
                "max_dim": max_dim,
                "text": text
            }),
        ),
        Err(error) => McpResponse::Error(format!("{error}")),
    }
}

async fn process_get_icon(
    backend: &Backend,
    config: &BackendConfig,
    icon_id: u32,
    hires: bool,
    max_dim: u32,
    language: Language,
) -> McpResponse {
    let (low_res, high_res, localized, has_hires) = icons::paths(backend, icon_id, language);
    let wanted = match hires {
        true => high_res.clone(),
        false => low_res.clone(),
    };
    let texture = match backend
        .files()
        .read_texture(&wanted, Some(max_dim.min(u32::from(u16::MAX)) as u16))
        .await
    {
        Ok(decoded) => decoded,
        Err(error) => return McpResponse::Error(format!("{wanted}: {error}")),
    };

    let (uses, total_uses) = match icons::refs(backend, config).await {
        Ok(refs) => {
            let all = refs.uses(icon_id);
            let total = all.len();
            let page = all
                .iter()
                .take(icons::MAX_USES)
                .map(|held| {
                    serde_json::json!({
                        "sheet": refs.sheet_name(held.sheet),
                        "row_id": held.row,
                        "subrow_id": held.subrow
                    })
                })
                .collect::<Vec<_>>();
            (page, total)
        }
        Err(error) => return McpResponse::Error(format!("{error}")),
    };
    let truncated = total_uses > uses.len();
    image_response(
        texture.image,
        serde_json::json!({
            "icon_id": icon_id,
            "tex_path": low_res,
            "hires_tex_path": high_res,
            "used_path": wanted,
            "hires": has_hires,
            "localized": localized,
            "requested_hires": hires,
            "source_width": texture.source[0],
            "source_height": texture.source[1],
            "use_count": total_uses,
            "uses_truncated": truncated,
            "uses": uses
        }),
    )
}

async fn process_list_icon_sets(
    backend: &Backend,
    config: &BackendConfig,
    query: Option<&str>,
) -> McpResponse {
    match icons::list_sets(backend, config, query).await {
        Ok(sets) => McpResponse::Success(
            serde_json::json!({
                "count": sets.len(),
                "sets": sets
                    .iter()
                    .map(|set| serde_json::json!({
                        "name": set.name,
                        "kind": set.kind,
                        "count": set.count
                    }))
                    .collect::<Vec<_>>()
            })
            .to_string(),
        ),
        Err(error) => McpResponse::Error(format!("{error}")),
    }
}

async fn process_get_icon_set(
    backend: &Backend,
    config: &BackendConfig,
    set: &str,
    page_size: usize,
    start_page: usize,
    end_page: Option<usize>,
) -> McpResponse {
    let (ids, kind) = match icons::set_ids(backend, config, set).await {
        Ok(found) => found,
        Err(error) => return McpResponse::Error(format!("{error}")),
    };
    let page_size = page_size.clamp(1, icons::MAX_PAGE);
    let total = ids.len();
    let page_count = total.div_ceil(page_size).max(1);
    let start_page = start_page.max(1);
    let end_page = end_page.unwrap_or(start_page).max(start_page);
    let from = (start_page - 1).saturating_mul(page_size);
    let to = end_page.saturating_mul(page_size).min(total);
    let slice = if from >= total { &[][..] } else { &ids[from..to] };
    McpResponse::Success(
        serde_json::json!({
            "set": set,
            "kind": kind,
            "total": total,
            "page_size": page_size,
            "page_count": page_count,
            "start_page": start_page,
            "end_page": end_page,
            "count": slice.len(),
            "ids": slice
        })
        .to_string(),
    )
}

async fn dispatch_request(
    backend: &Backend,
    config: &BackendConfig,
    req: McpRequest,
) -> McpResponse {
    match req {
        McpRequest::ReadAsset {
            path,
            offset,
            limit,
        } => match assets::read_path(backend, &path, offset, limit).await {
            Ok(result) => McpResponse::Success(result),
            Err(error) => McpResponse::Error(format!("{error}")),
        },
        McpRequest::ReadAssetByHash {
            repository,
            category,
            hash,
            split,
            offset,
            limit,
        } => match assets::read_hash(backend, repository, category, hash, split, offset, limit)
            .await
        {
            Ok(result) => McpResponse::Success(result),
            Err(error) => McpResponse::Error(format!("{error}")),
        },
        McpRequest::CheckAssetPaths { paths } => match assets::exists_many(backend, &paths).await {
            Ok(result) => McpResponse::Success(result),
            Err(error) => McpResponse::Error(format!("{error}")),
        },
        McpRequest::ListAssetPaths {
            api_base,
            query,
            include_missing,
            include_unnamed,
            offset,
            limit,
        } => {
            match assets::list_paths(
                backend,
                &api_base,
                query.as_deref(),
                include_missing,
                include_unnamed,
                offset,
                limit,
            )
            .await
            {
                Ok(result) => McpResponse::Success(result),
                Err(error) => McpResponse::Error(format!("{error}")),
            }
        }
        McpRequest::InspectAsset {
            api_base,
            path,
            max_items,
            output,
        } => match output {
            Some(output) => {
                match export::inspect_to_folder(backend, &path, &api_base, &output, max_items).await
                {
                    Ok(result) => McpResponse::Success(result),
                    Err(error) => McpResponse::Error(format!("{error}")),
                }
            }
            None => match assets::inspect_path(backend, &path, max_items).await {
                Ok(result) => McpResponse::Success(result),
                Err(error) => McpResponse::Error(format!("{error}")),
            },
        },
        McpRequest::InspectAssetByHash {
            repository,
            category,
            hash,
            split,
            max_items,
        } => {
            match assets::inspect_hash(backend, repository, category, hash, split, max_items).await
            {
                Ok(result) => McpResponse::Success(result),
                Err(error) => McpResponse::Error(format!("{error}")),
            }
        }
        McpRequest::RenderAsset {
            path,
            max_dim,
            text,
            yaw,
            pitch,
            distance,
            zoom,
        } => {
            process_render_asset(
                backend,
                &path,
                max_dim,
                text.as_deref(),
                yaw,
                pitch,
                distance,
                zoom,
            )
            .await
        }
        McpRequest::ExportAsset {
            api_base,
            paths,
            query,
            match_mode,
            stream,
            limit,
            output,
            max_dim,
        } => {
            match export::export_assets(
                backend,
                export::AssetExport {
                    paths,
                    query: query.as_deref(),
                    match_mode,
                    api_base: &api_base,
                    stream,
                    limit,
                    output: &output,
                    max_dim,
                },
            )
            .await
            {
                Ok(result) => McpResponse::Success(result),
                Err(error) => McpResponse::Error(format!("{error}")),
            }
        }
        McpRequest::FindUldUsingTexture {
            api_base,
            texture_path,
            query,
            match_mode,
            offset,
            limit,
        } => {
            match assets::find_uld_using_texture(
                backend,
                &api_base,
                &texture_path,
                query.as_deref(),
                match_mode,
                offset,
                limit,
            )
            .await
            {
                Ok(result) => McpResponse::Success(result),
                Err(error) => McpResponse::Error(format!("{error}")),
            }
        }
        McpRequest::ListSheets {
            query,
            include_misc,
            offset,
            limit,
        } => McpResponse::Success(process_list_sheets(
            backend,
            query.as_deref(),
            include_misc,
            offset,
            limit,
        )),
        McpRequest::GetSheetSchema { name, include_raw } => {
            process_get_sheet_schema(backend, &name, include_raw).await
        }
        McpRequest::QueryRows {
            name,
            filter,
            columns,
            offset,
            limit,
            row_offset,
            max_rows,
            count_total,
            resolve_links,
            matched_columns,
            format,
            language,
        } => {
            process_query_rows(
                backend,
                QueryRowsOptions {
                    name: &name,
                    filter: filter.as_deref(),
                    columns: columns.as_deref(),
                    offset,
                    limit,
                    row_offset,
                    max_rows,
                    count_total,
                    resolve_links,
                    matched_columns,
                    format,
                    language,
                },
            )
            .await
        }
        McpRequest::ExportSheet {
            name,
            filter,
            columns,
            resolve_links,
            limit,
            output,
            language,
        } => {
            match export::export_sheet(
                backend,
                export::SheetExport {
                    name: &name,
                    filter: filter.as_deref(),
                    columns: columns.as_deref(),
                    resolve_links,
                    limit,
                    output: &output,
                    language,
                },
            )
            .await
            {
                Ok(result) => McpResponse::Success(result),
                Err(error) => McpResponse::Error(format!("{error}")),
            }
        }
        McpRequest::GetRow {
            name,
            row_id,
            subrow_id,
            columns,
            format,
            language,
        } => {
            process_get_row(
                backend,
                &name,
                row_id,
                subrow_id,
                columns.as_deref(),
                format,
                language,
            )
            .await
        }
        McpRequest::ValidateSchema { text } => McpResponse::Success(process_validate_schema(&text)),
        McpRequest::GetReferencingSheets { target_sheet } => {
            process_get_referencing_sheets(backend, config, &target_sheet).await
        }
        McpRequest::ResolveLink {
            name,
            row_id,
            subrow_id,
            column,
            target_columns,
            format,
            language,
        } => {
            process_resolve_link(
                backend,
                ResolveLinkOptions {
                    name: &name,
                    row_id,
                    subrow_id,
                    column: &column,
                    target_columns: target_columns.as_deref(),
                    format,
                    language,
                },
            )
            .await
        }
        McpRequest::ListIconSets { query } => {
            process_list_icon_sets(backend, config, query.as_deref()).await
        }
        McpRequest::GetIconSet {
            set,
            page_size,
            start_page,
            end_page,
        } => process_get_icon_set(backend, config, &set, page_size, start_page, end_page).await,
        McpRequest::GetIcon {
            icon_id,
            hires,
            max_dim,
            language,
        } => process_get_icon(backend, config, icon_id, hires, max_dim, language).await,
    }
}

/// The loopback port the HTTP transport serves on.
pub const MCP_PORT: u16 = 3001;

pub struct McpHandle {
    shutdown: tokio_util::sync::CancellationToken,
    server_join: Option<std::thread::JoinHandle<()>>,
    worker_join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for McpHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(join) = self.server_join.take() {
            let _ = join.join();
        }
        if let Some(join) = self.worker_join.take() {
            let _ = join.join();
        }
    }
}

/// Build the backend and answer requests off the channel. Every transport shares this, because the
/// backend is `!Send` and has to live on a thread of its own either way.
fn spawn_worker(
    config: BackendConfig,
    shutdown: tokio_util::sync::CancellationToken,
) -> (McpChannel, std::thread::JoinHandle<()>) {
    let (request_tx, mut request_rx) =
        mpsc::channel::<(McpRequest, oneshot::Sender<McpResponse>)>(64);

    let worker_join = std::thread::Builder::new()
        .name("mcp-worker".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Failed to build tokio runtime for MCP worker");

            let backend = match rt.block_on(Backend::new(config.clone())) {
                Ok(backend) => backend,
                Err(e) => {
                    log::error!("MCP backend 初始化失败: {e}");
                    return;
                }
            };

            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                loop {
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        request = request_rx.recv() => {
                            let Some((req, resp_tx)) = request else {
                                break;
                            };
                            let backend = backend.clone();
                            let config = config.clone();
                            tokio::task::spawn_local(async move {
                                let mut resp_tx = resp_tx;
                                tokio::select! {
                                    () = resp_tx.closed() => {}
                                    response = dispatch_request(&backend, &config, req) => {
                                        let _ = resp_tx.send(response);
                                    }
                                }
                            });
                        }
                    }
                }
            });
        })
        .expect("Failed to spawn MCP worker thread");

    (request_tx, worker_join)
}

/// The settings the desktop app persisted, read without opening a window. `None` when the app has
/// never been set up, or when the file it writes cannot be read.
pub fn load_saved_config() -> Option<BackendConfig> {
    let text = std::fs::read_to_string(crate::settings::persistence_file()?).ok()?;
    let store: HashMap<String, String> = ron::from_str(&text).ok()?;
    let memory: egui::Memory = ron::from_str(store.get("egui")?).ok()?;

    let ctx = egui::Context::default();
    ctx.memory_mut(|current| *current = memory);
    crate::settings::migrate_backend_config(&ctx);
    crate::settings::BACKEND_CONFIG.try_get(&ctx).flatten()
}

/// Serve MCP over stdin/stdout, for a client that launches this process on demand.
pub fn serve_stdio(config: BackendConfig) -> anyhow::Result<()> {
    use rmcp::ServiceExt as _;

    let shutdown = tokio_util::sync::CancellationToken::new();
    let (request_tx, worker_join) = spawn_worker(config.clone(), shutdown.clone());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = rt.block_on(async move {
        let handler = McpHandler::new(request_tx, config, Language::ChineseSimplified);
        let service = handler.serve(rmcp::transport::io::stdio()).await?;
        service.waiting().await?;
        Ok::<(), anyhow::Error>(())
    });

    shutdown.cancel();
    let _ = worker_join.join();
    result
}

pub fn start(config: BackendConfig) -> McpHandle {
    let shutdown = tokio_util::sync::CancellationToken::new();
    let (request_tx, worker_join) = spawn_worker(config.clone(), shutdown.clone());

    let server_shutdown = shutdown.clone();
    let server_join = std::thread::Builder::new()
        .name("mcp-server".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Failed to build tokio runtime for MCP server");

            rt.block_on(async move {
                let handler = McpHandler::new(request_tx, config, Language::ChineseSimplified);
                let ct = tokio_util::sync::CancellationToken::new();

                let config =
                    rmcp::transport::streamable_http_server::StreamableHttpServerConfig::default()
                        .with_legacy_session_mode(false)
                        .with_cancellation_token(ct.child_token());

                let service =
                    rmcp::transport::streamable_http_server::StreamableHttpService::new(
                        move || Ok(handler.clone()),
                        std::sync::Arc::new(
                            rmcp::transport::streamable_http_server::session::never::NeverSessionManager::default(),
                        ),
                        config,
                    );

                let router = axum::Router::new().nest_service("/mcp", service);

                let listener = match tokio::net::TcpListener::bind(("127.0.0.1", MCP_PORT)).await {
                    Ok(listener) => listener,
                    Err(e) => {
                        log::error!("MCP 服务器无法监听 127.0.0.1:{MCP_PORT}: {e}");
                        return;
                    }
                };
                log::info!("MCP 服务器已启动 http://127.0.0.1:{MCP_PORT}/mcp");

                let shutdown_ct = ct.clone();
                let server =
                    axum::serve(listener, router).with_graceful_shutdown(async move {
                        server_shutdown.cancelled().await;
                        shutdown_ct.cancel();
                    });

                if let Err(e) = server.await {
                    log::error!("MCP 服务器错误: {e}");
                }
            });
        })
        .expect("Failed to spawn MCP server thread");

    McpHandle {
        shutdown,
        server_join: Some(server_join),
        worker_join: Some(worker_join),
    }
}
