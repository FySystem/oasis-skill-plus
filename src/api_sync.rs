//! Synchronisation of the new API Markdown tree.

use crate::{
    api::ApiClient,
    index::{render_api_symbol_index, ApiSymbolIndexRow},
    manifest::{hash_content, SCHEMA_VERSION},
    markdown::{relative_markdown_path, sanitize_path_segment},
};
use anyhow::{Context, Result};
use futures::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::fs;

pub const API_OUTPUT_ROOT: &str = "docs/api";
pub const API_MANIFEST_PATH: &str = ".oasis-sync/api-manifest.json";
pub const API_SYMBOL_INDEX_PATH: &str = "docs/api/symbol-index.tsv";
pub const API_FAMILIES: [&str; 1] = ["api"];

/// A single API detail document. `description` is kept in memory for the
/// symbol index and omitted from the persisted manifest, matching JavaScript.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiEntity {
    pub family: String,
    pub name: String,
    #[serde(rename = "pathHash", alias = "path_hash", default)]
    pub path_hash: String,
    #[serde(rename = "sourcePath", alias = "source_path")]
    pub source_path: String,
    #[serde(rename = "outputPath", alias = "output_path")]
    pub output_path: String,
    #[serde(rename = "bucketPath", alias = "bucket_path", default)]
    pub bucket_path: Vec<String>,
    #[serde(default, skip_serializing)]
    pub description: String,
    #[serde(rename = "contentHash", alias = "content_hash", default)]
    pub content_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FamilySummary {
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiManifest {
    #[serde(
        rename = "schemaVersion",
        alias = "schema_version",
        default = "api_schema_version"
    )]
    pub schema_version: u32,
    #[serde(rename = "lastSyncedAt", default)]
    pub last_synced_at: Option<String>,
    #[serde(default)]
    pub families: HashMap<String, FamilySummary>,
    #[serde(default)]
    pub entities: Vec<ApiEntity>,
    #[serde(
        rename = "failedDocuments",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub failed_documents: Vec<String>,
}

fn api_schema_version() -> u32 {
    SCHEMA_VERSION
}

impl Default for ApiManifest {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            last_synced_at: None,
            families: HashMap::new(),
            entities: Vec::new(),
            failed_documents: Vec::new(),
        }
    }
}

pub fn create_empty_api_manifest() -> ApiManifest {
    ApiManifest::default()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApiManifestDiff {
    pub created: Vec<ApiEntity>,
    pub updated: Vec<ApiEntity>,
    pub deleted: Vec<ApiEntity>,
}

fn equivalent(previous: &ApiEntity, next: &ApiEntity) -> bool {
    previous.family == next.family
        && previous.name == next.name
        && previous.output_path == next.output_path
        && previous.content_hash == next.content_hash
}

/// Compare manifests by source JSON path, matching the original synchronizer.
pub fn diff_api_manifest(previous: &ApiManifest, next: &ApiManifest) -> ApiManifestDiff {
    let old: HashMap<&str, &ApiEntity> = previous
        .entities
        .iter()
        .map(|e| (e.source_path.as_str(), e))
        .collect();
    let current: HashMap<&str, &ApiEntity> = next
        .entities
        .iter()
        .map(|e| (e.source_path.as_str(), e))
        .collect();
    let mut diff = ApiManifestDiff::default();
    for entity in &next.entities {
        match old.get(entity.source_path.as_str()) {
            None => diff.created.push(entity.clone()),
            Some(previous) if !equivalent(previous, entity) => diff.updated.push(entity.clone()),
            _ => {}
        }
    }
    for entity in &previous.entities {
        if !current.contains_key(entity.source_path.as_str()) {
            diff.deleted.push(entity.clone());
        }
    }
    diff
}

pub async fn load_api_manifest(path: impl AsRef<Path>) -> Result<ApiManifest> {
    match fs::read_to_string(path).await {
        Ok(raw) => Ok(serde_json::from_str(&raw).context("invalid API manifest JSON")?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ApiManifest::default()),
        Err(error) => Err(error.into()),
    }
}

pub async fn save_api_manifest(path: impl AsRef<Path>, manifest: &ApiManifest) -> Result<()> {
    if let Some(parent) = path.as_ref().parent() {
        fs::create_dir_all(parent).await?;
    }
    let mut text = serde_json::to_string_pretty(manifest)?;
    text.push('\n');
    fs::write(path, text).await?;
    Ok(())
}

pub fn normalize_api_source_path(_family: &str, source_path: &str) -> String {
    source_path
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_owned()
}

pub fn build_api_output_path(_family: &str, source_path: &str, _bucket_path: &[String]) -> String {
    let path = source_path
        .strip_prefix("api/")
        .unwrap_or(source_path)
        .trim_end_matches(".md");
    format!(
        "{API_OUTPUT_ROOT}/{}.md",
        path.split('/')
            .map(sanitize_path_segment)
            .collect::<Vec<_>>()
            .join("/")
    )
}

#[derive(Debug, Clone)]
struct IndexNode {
    label: String,
    entity: bool,
    output_path: String,
    children: Vec<IndexNode>,
}

fn string_value(value: Option<&Value>) -> String {
    value
        .map(|value| {
            value
                .as_str()
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| value.to_string())
        })
        .unwrap_or_default()
}

fn flatten_docs(
    nodes: &Value,
    ancestry: &[String],
    records: &mut Vec<ApiEntity>,
    index_nodes: &mut Vec<IndexNode>,
) {
    let Some(nodes) = nodes.as_array() else {
        return;
    };
    for node in nodes {
        let label = string_value(node.get("title").or_else(|| node.get("name")));
        let path_hash = string_value(node.get("path_hash"));
        let is_file = node.get("type").and_then(Value::as_str) == Some("file");
        if is_file && !path_hash.is_empty() {
            let source_path = string_value(node.get("path"));
            let output_path = build_api_output_path("api", &source_path, ancestry);
            records.push(ApiEntity {
                family: "api".into(),
                name: label.clone(),
                path_hash,
                source_path,
                output_path: output_path.clone(),
                bucket_path: ancestry.to_vec(),
                ..Default::default()
            });
            index_nodes.push(IndexNode {
                label,
                entity: true,
                output_path,
                children: Vec::new(),
            });
        } else {
            let mut path = ancestry.to_vec();
            if !label.is_empty() {
                path.push(label.clone());
            }
            let mut children = Vec::new();
            flatten_docs(
                node.get("children").unwrap_or(&Value::Null),
                &path,
                records,
                &mut children,
            );
            index_nodes.push(IndexNode {
                label,
                entity: false,
                output_path: String::new(),
                children,
            });
        }
    }
}

fn build_tree_index(
    title: &str,
    index_path: &str,
    nodes: &[IndexNode],
    paths: &HashSet<&str>,
) -> String {
    let mut lines = vec![format!("# {title}"), String::new()];
    fn visit(
        lines: &mut Vec<String>,
        index_path: &str,
        nodes: &[IndexNode],
        depth: usize,
        paths: &HashSet<&str>,
    ) {
        for node in nodes {
            if node.entity {
                if !paths.contains(node.output_path.as_str()) {
                    continue;
                }
                lines.push(format!(
                    "- [{}]({})",
                    node.label,
                    relative_markdown_path(index_path, &node.output_path)
                ));
            } else {
                lines.push(format!("{} {}", "#".repeat(depth.min(6)), node.label));
                lines.push(String::new());
                visit(lines, index_path, &node.children, depth + 1, paths);
            }
        }
    }
    visit(&mut lines, index_path, nodes, 2, paths);
    lines.push(String::new());
    lines.join("\n")
}

fn build_root_index(summaries: &HashMap<String, FamilySummary>) -> String {
    let mut lines = vec!["# 绿洲开发者 API 索引".to_owned(), String::new()];
    for family in API_FAMILIES {
        let count = summaries
            .get(family)
            .map(|summary| summary.count)
            .unwrap_or(0);
        lines.extend([
            format!("## {family}"),
            String::new(),
            format!("- [{family} 索引](./{family}/000_索引.md)"),
            format!("- Entities: {count}"),
            String::new(),
        ]);
    }
    lines.join("\n")
}

fn symbol_index(entities: &[ApiEntity]) -> String {
    let rows = entities
        .iter()
        .map(|entity| {
            let mut symbol_path = entity.bucket_path.join(" / ");
            if !symbol_path.is_empty() {
                symbol_path.push_str(" / ");
            }
            symbol_path.push_str(&entity.name);
            ApiSymbolIndexRow {
                kind: entity.family.clone(),
                name: entity.name.clone(),
                symbol_path,
                source_json_path: entity.source_path.clone(),
                source_json_url: format!(
                    "https://developer.gp.qq.com/oasisapiweb/#/?path_hash={}",
                    entity.path_hash
                ),
                markdown_file: entity.output_path.clone(),
                description: entity.description.clone(),
            }
        })
        .collect::<Vec<_>>();
    render_api_symbol_index(&rows)
}

#[derive(Debug, Clone, Default)]
pub struct ApiSyncOptions {
    pub root_dir: PathBuf,
    pub detail_concurrency: usize,
}

impl ApiSyncOptions {
    pub fn in_dir(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            detail_concurrency: get_default_api_detail_concurrency(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApiSyncResult {
    pub total_entities: usize,
    pub failed_documents: Vec<String>,
    pub created_count: usize,
    pub updated_count: usize,
    pub deleted_count: usize,
    pub duration_ms: u128,
}

#[derive(Debug, Clone, Default)]
pub struct ApiProgress {
    pub phase: String,
    pub label: String,
    pub current: usize,
    pub total: usize,
    pub done: bool,
}

pub fn get_default_api_detail_concurrency() -> usize {
    std::thread::available_parallelism()
        .map(|parallelism| parallelism.get().saturating_mul(4))
        .unwrap_or(16)
        .clamp(16, 96)
}

fn emit(
    callback: &Option<Arc<dyn Fn(ApiProgress) + Send + Sync>>,
    phase: &str,
    current: usize,
    total: usize,
    done: bool,
) {
    if let Some(callback) = callback {
        callback(ApiProgress {
            phase: phase.to_owned(),
            label: match phase {
                "catalogs" => "正在加载 API 目录".to_owned(),
                "details" => "正在抓取 API 详情".to_owned(),
                _ => "正在写入本地文件".to_owned(),
            },
            current,
            total,
            done,
        });
    }
}

async fn write_if_changed(path: &Path, content: &str) -> Result<()> {
    if fs::read_to_string(path).await.ok().as_deref() == Some(content) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    fs::write(path, content).await?;
    Ok(())
}

fn absolute_path(root: &Path, relative: &str) -> PathBuf {
    root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))
}

async fn remove_stale(root: &Path, relative: &str) -> Result<()> {
    let root = fs::canonicalize(root).await?;
    let target = absolute_path(&root, relative);
    if target != root && target.strip_prefix(&root).is_err() {
        anyhow::bail!(
            "refusing to remove path outside workspace: {}",
            target.display()
        );
    }
    match fs::remove_file(&target).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let stop = absolute_path(&root, API_OUTPUT_ROOT);
    let mut directory = target.parent().map(Path::to_path_buf);
    while let Some(current) = directory {
        if current == stop || current == root {
            break;
        }
        let mut entries = fs::read_dir(&current).await?;
        if entries.next_entry().await?.is_some() {
            break;
        }
        fs::remove_dir(&current).await?;
        directory = current.parent().map(Path::to_path_buf);
    }
    Ok(())
}

/// Synchronise all API families into `docs/api` under `options.root_dir`.
pub async fn sync_api<C>(
    client: Arc<C>,
    options: ApiSyncOptions,
    on_progress: Option<Arc<dyn Fn(ApiProgress) + Send + Sync>>,
) -> Result<ApiSyncResult>
where
    C: ApiClient + 'static,
{
    let started = SystemTime::now();
    let root = options.root_dir;
    fs::create_dir_all(&root).await?;
    let manifest_path = absolute_path(&root, API_MANIFEST_PATH);
    let previous = load_api_manifest(&manifest_path).await?;

    emit(&on_progress, "catalogs", 0, 1, false);
    let catalog = client.fetch_catalog().await?;
    let mut records = Vec::new();
    let mut nodes = Vec::new();
    flatten_docs(&catalog, &[], &mut records, &mut nodes);
    emit(&on_progress, "catalogs", 1, 1, true);

    let previous_by_source: HashMap<&str, &ApiEntity> = previous
        .entities
        .iter()
        .map(|entity| (entity.source_path.as_str(), entity))
        .collect();
    let total_details = records.len();
    emit(&on_progress, "details", 0, total_details, total_details == 0);
    let client = client.as_ref();
    let mut details = stream::iter(records)
        .map(|record| async move {
            let result = client
                .fetch_catalog_detail(&record.path_hash, &record.source_path)
                .await;
            (record, result)
        })
        .buffer_unordered(options.detail_concurrency.max(1));
    let mut detail_done = 0;
    let mut rendered = Vec::with_capacity(total_details);
    let mut bodies = HashMap::new();
    let mut failed_documents = Vec::new();
    while let Some((mut record, result)) = details.next().await {
        match result {
            Ok(mut detail) => {
                if let Some(hash) = detail["path_hash"].as_str().filter(|s| !s.is_empty()) {
                    if hash != record.path_hash {
                        record.path_hash = hash.to_owned();
                    }
                }
                record.description = detail["title"].as_str().unwrap_or(&record.name).to_owned();
                let body = match detail.get_mut("markdown").map(Value::take) {
                    Some(Value::String(body)) => body,
                    _ => String::new(),
                };
                record.content_hash = hash_content(&body);
                bodies.insert(record.output_path.clone(), body);
                rendered.push(record);
            }
            Err(error) => {
                let mut failure = format!("{}：{error:#}", record.source_path);
                if let Some(&old) = previous_by_source.get(record.source_path.as_str()) {
                    if fs::try_exists(absolute_path(&root, &old.output_path)).await? {
                        rendered.push(old.clone());
                        failure.push_str("（已保留本地旧版）");
                    }
                }
                failed_documents.push(failure);
            }
        }
        detail_done += 1;
        emit(
            &on_progress,
            "details",
            detail_done,
            total_details,
            detail_done == total_details,
        );
    }
    rendered.sort_by(|left, right| left.output_path.cmp(&right.output_path));
    failed_documents.sort_unstable();

    let next = ApiManifest {
        schema_version: SCHEMA_VERSION,
        last_synced_at: Some(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .to_string(),
        ),
        families: HashMap::from([(
            "api".to_owned(),
            FamilySummary {
                count: rendered.len(),
            },
        )]),
        entities: rendered,
        failed_documents,
    };
    let diff = diff_api_manifest(&previous, &next);
    let next_paths: HashSet<&str> = next
        .entities
        .iter()
        .map(|entity| entity.output_path.as_str())
        .collect();
    let stale_paths: Vec<String> = previous
        .entities
        .iter()
        .filter(|entity| !next_paths.contains(entity.output_path.as_str()))
        .map(|entity| entity.output_path.clone())
        .collect();

    let finalize_total = next.entities.len() + API_FAMILIES.len() + stale_paths.len() + 3;
    let mut finalize_done = 0usize;
    emit(&on_progress, "finalize", 0, finalize_total, false);
    let mut tick_finalize = |callback: &Option<Arc<dyn Fn(ApiProgress) + Send + Sync>>| {
        finalize_done += 1;
        emit(
            callback,
            "finalize",
            finalize_done,
            finalize_total,
            finalize_done == finalize_total,
        );
    };

    let mut restored_count = 0usize;
    for entity in &next.entities {
        // 失败时沿用旧记录，不重写原文件。
        if let Some(body) = bodies.get(&entity.output_path) {
            let output = absolute_path(&root, &entity.output_path);
            let unchanged = previous_by_source
                .get(entity.source_path.as_str())
                .is_some_and(|old| equivalent(old, entity));
            if !unchanged || !fs::try_exists(&output).await? {
                write_if_changed(&output, body).await?;
                restored_count += usize::from(unchanged);
            }
        }
        tick_finalize(&on_progress);
    }
    for stale in stale_paths {
        remove_stale(&root, &stale).await?;
        tick_finalize(&on_progress);
    }

    for family in API_FAMILIES {
        let index_path = format!("{API_OUTPUT_ROOT}/{family}/000_索引.md");
        let body = build_tree_index(
            &format!("{family} API 索引"),
            &index_path,
            &nodes,
            &next_paths,
        );
        write_if_changed(&absolute_path(&root, &index_path), &body).await?;
        tick_finalize(&on_progress);
    }
    write_if_changed(
        &absolute_path(&root, &format!("{API_OUTPUT_ROOT}/000_索引.md")),
        &build_root_index(&next.families),
    )
    .await?;
    tick_finalize(&on_progress);
    write_if_changed(
        &absolute_path(&root, API_SYMBOL_INDEX_PATH),
        &symbol_index(&next.entities),
    )
    .await?;
    tick_finalize(&on_progress);
    save_api_manifest(&manifest_path, &next).await?;
    tick_finalize(&on_progress);

    let duration_ms = started.elapsed().unwrap_or_default().as_millis();
    Ok(ApiSyncResult {
        total_entities: next.entities.len(),
        failed_documents: next.failed_documents,
        created_count: diff.created.len() + restored_count,
        updated_count: diff.updated.len(),
        deleted_count: diff.deleted.len(),
        duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_paths_follow_catalog_paths() {
        assert_eq!(
            build_api_output_path("api", "api/manual/入门.md", &[]),
            "docs/api/manual/入门.md"
        );
        assert_eq!(
            build_api_output_path("api", "api/auto/Pawn.md", &[]),
            "docs/api/auto/Pawn.md"
        );
    }

    #[test]
    fn symbol_index_includes_bucket_path() {
        let text = symbol_index(&[ApiEntity {
            family: "cppenum".into(),
            name: "Phase".into(),
            path_hash: "cppenum/Phase".into(),
            source_path: "cppenum/detail/Phase.json".into(),
            output_path: "docs/api/cppenum/A/Phase.md".into(),
            bucket_path: vec!["A".into()],
            ..Default::default()
        }]);
        assert!(text.contains("cppenum\tPhase\tA / Phase"));
    }
}
