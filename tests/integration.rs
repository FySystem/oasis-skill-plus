use anyhow::Result;
use async_trait::async_trait;
use oasis_skill_plus::{
    api::{
        ApiClient, CategoryTree, ImageDownload, MissingDocument, WikiClient, DEFAULT_API_BASE_URL,
        DEFAULT_WIKI_BASE_URL,
    },
    api_sync::{sync_api, ApiManifest, ApiSyncOptions},
    manifest::Manifest,
    sync::{sync_wiki, SyncOptions},
};
use serde_json::{json, Value};
use std::{fs, sync::Arc};
use wiremock::{
    matchers::{body_json, method, path},
    Mock, MockServer, ResponseTemplate,
};

struct WikiFixture;

#[async_trait]
impl WikiClient for WikiFixture {
    async fn fetch_category_tree(&self) -> Result<CategoryTree> {
        Ok(CategoryTree {
            tree: json!([{
                "label": "Getting Started",
                "type": 0,
                "children": [{"id": "42", "label": "Hello", "type": 1}]
            }]),
            version: 7,
            update_time: 8,
        })
    }

    async fn fetch_article(&self, id: &str) -> Result<oasis_skill_plus::Article> {
        Ok(oasis_skill_plus::Article {
            id: id.to_owned(),
            title: "Hello".to_owned(),
            body: "# Hello\n\nSee [the guide](https://developer.gp.qq.com/oasiswikiweb/#/index?path_hash=42)."
                .to_owned(),
            update_time: 8,
            add_time: 7,
        })
    }

    async fn download_image(&self, _url: &str) -> Result<ImageDownload> {
        Ok(ImageDownload {
            bytes: b"png".to_vec(),
            content_type: "image/png".to_owned(),
        })
    }
}

struct EmptyWikiFixture;

#[async_trait]
impl WikiClient for EmptyWikiFixture {
    async fn fetch_category_tree(&self) -> Result<CategoryTree> {
        Ok(CategoryTree {
            tree: json!([]),
            version: 8,
            update_time: 9,
        })
    }

    async fn fetch_article(&self, id: &str) -> Result<oasis_skill_plus::Article> {
        Err(anyhow::anyhow!("unexpected article request: {id}"))
    }

    async fn download_image(&self, url: &str) -> Result<ImageDownload> {
        Err(anyhow::anyhow!("unexpected image request: {url}"))
    }
}

struct ApiFixture;

#[async_trait]
impl ApiClient for ApiFixture {
    async fn fetch_catalog(&self) -> Result<Value> {
        Ok(json!([{"type":"dir","name":"指南","children":[
            {"type":"file","name":"入门","title":"入门","path_hash":"intro","path":"api/manual/入门.md","children":[]},
            {"type":"file","name":"Pawn","title":"Pawn API","path_hash":"pawn","path":"api/auto/Pawn.md","children":[]}
        ]}]))
    }

    async fn fetch_detail(&self, path_hash: &str) -> Result<Value> {
        Ok(
            json!({"title":path_hash,"path_hash":path_hash,"markdown":format!("# {path_hash}\n\nAPI 文档正文")}),
        )
    }
}

#[tokio::test]
async fn wiki_sync_writes_documents_indexes_and_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let result = sync_wiki(
        Arc::new(WikiFixture),
        SyncOptions {
            root_dir: temp.path().to_path_buf(),
            article_concurrency: 2,
            image_concurrency: 2,
        },
        None,
    )
    .await
    .unwrap();

    assert_eq!(result.total_articles, 1);
    assert_eq!(result.created_count, 1);
    assert!(temp
        .path()
        .join("docs/wiki/Getting Started/42_Hello.md")
        .is_file());
    assert!(temp.path().join("docs/wiki/000_索引.md").is_file());
    let index = fs::read_to_string(temp.path().join("docs/wiki/article-index.tsv")).unwrap();
    assert!(index.starts_with("id\ttitle\twiki_path\turl\tfile\n"));
    let manifest = fs::read_to_string(temp.path().join(".oasis-sync/manifest.json")).unwrap();
    assert!(manifest.contains("schemaVersion"));
}

#[tokio::test]
async fn wiki_sync_removes_documents_removed_from_remote_tree() {
    let temp = tempfile::tempdir().unwrap();
    sync_wiki(
        Arc::new(WikiFixture),
        SyncOptions::in_dir(temp.path()),
        None,
    )
    .await
    .unwrap();
    let document = temp.path().join("docs/wiki/Getting Started/42_Hello.md");
    assert!(document.is_file());

    let result = sync_wiki(
        Arc::new(EmptyWikiFixture),
        SyncOptions::in_dir(temp.path()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(result.deleted_count, 1);
    assert!(!document.exists());
}

#[tokio::test]
async fn wiki_sync_repairs_missing_documents_and_indexes_from_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let options = SyncOptions::in_dir(temp.path());
    sync_wiki(Arc::new(WikiFixture), options.clone(), None)
        .await
        .unwrap();
    let document = temp.path().join("docs/wiki/Getting Started/42_Hello.md");
    fs::remove_file(&document).unwrap();
    fs::remove_file(temp.path().join("docs/wiki/000_索引.md")).unwrap();
    fs::remove_file(temp.path().join("docs/wiki/article-index.tsv")).unwrap();

    let result = sync_wiki(Arc::new(WikiFixture), options, None)
        .await
        .unwrap();
    assert_eq!(result.created_count, 0);
    assert_eq!(result.updated_count, 0);
    assert!(document.is_file());
    assert!(temp.path().join("docs/wiki/000_索引.md").is_file());
    assert!(temp.path().join("docs/wiki/article-index.tsv").is_file());

    let manifest: Manifest = serde_json::from_str(
        &fs::read_to_string(temp.path().join(".oasis-sync/manifest.json")).unwrap(),
    )
    .unwrap();
    for article in manifest.articles {
        assert!(temp.path().join(article.output_path).is_file());
    }
}

#[tokio::test]
async fn api_sync_writes_all_families_and_searchable_symbol_index() {
    let temp = tempfile::tempdir().unwrap();
    let result = sync_api(
        Arc::new(ApiFixture),
        ApiSyncOptions {
            root_dir: temp.path().to_path_buf(),
            detail_concurrency: 4,
        },
        None,
    )
    .await
    .unwrap();

    assert_eq!(result.total_entities, 2);
    assert_eq!(result.created_count, 2);
    assert!(temp.path().join("docs/api/000_索引.md").is_file());
    assert!(temp.path().join("docs/api/manual/入门.md").is_file());
    assert!(temp.path().join("docs/api/auto/Pawn.md").is_file());
    assert!(temp.path().join("docs/api/symbol-index.tsv").is_file());
    let symbols = fs::read_to_string(temp.path().join("docs/api/symbol-index.tsv")).unwrap();
    assert!(symbols.starts_with(
        "kind\tname\tsymbol_path\tsource_json_path\tsource_json_url\tmarkdown_file\tdescription\n"
    ));
    assert!(symbols.contains("Pawn API"));
    let manifest = fs::read_to_string(temp.path().join(".oasis-sync/api-manifest.json")).unwrap();
    assert!(manifest.contains("schemaVersion"));
}

#[tokio::test]
async fn api_sync_repairs_missing_documents_and_indexes_from_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let options = ApiSyncOptions {
        root_dir: temp.path().to_path_buf(),
        detail_concurrency: 4,
    };
    sync_api(Arc::new(ApiFixture), options.clone(), None)
        .await
        .unwrap();
    let manifest_path = temp.path().join(".oasis-sync/api-manifest.json");
    let manifest: ApiManifest =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    let document = temp.path().join(&manifest.entities[0].output_path);
    fs::remove_file(&document).unwrap();
    fs::remove_file(temp.path().join("docs/api/000_索引.md")).unwrap();
    fs::remove_file(temp.path().join("docs/api/symbol-index.tsv")).unwrap();

    let result = sync_api(Arc::new(ApiFixture), options, None).await.unwrap();
    // API 摘要把恢复缺失实体计入 created，正文和索引必须实际恢复。
    assert_eq!(result.created_count, 1);
    assert_eq!(result.updated_count, 0);
    assert!(document.is_file());
    assert!(temp.path().join("docs/api/000_索引.md").is_file());
    assert!(temp.path().join("docs/api/symbol-index.tsv").is_file());
    for entity in manifest.entities {
        assert!(temp.path().join(entity.output_path).is_file());
    }
}

#[tokio::test]
async fn api_sync_recovers_moved_document_by_exact_filename() {
    let server = MockServer::start().await;
    let source_path = "api/auto/VehicleSkill/VehicleFlySkillHandle.md";
    let moved_path = "auto/VehicleSkill/CG041_FlyCar/VehicleFlySkillHandle.md";
    for (endpoint, request, response) in [
        (
            "GetTree",
            json!({"category":"api"}),
            json!({"code":0,"data":{"items":[
                {"type":"file","title":"VehicleFlySkillHandle","path_hash":"78ejdGpT","path":source_path}
            ]}}),
        ),
        (
            "GetDocument",
            json!({"category":"api","path_hash":"78ejdGpT"}),
            json!({"code":170004,"msg":"content not found"}),
        ),
        (
            "Search",
            json!({"repos":["api"],"query":"VehicleFlySkillHandle","page":1,"pageSize":20}),
            json!({"code":0,"data":{"apiResults":{"hits":[
                {"path":"auto/VehicleSkill/CG041_FlyCar/VehicleMultiMoveSkillHandle.md","path_hash":"0B6hPOK2"},
                {"path":moved_path,"path_hash":"jOa_OQDa"},
                {"path":moved_path,"path_hash":"jOa_OQDa"}
            ]}}}),
        ),
        (
            "GetDocument",
            json!({"category":"api","path_hash":"jOa_OQDa"}),
            json!({"code":0,"data":{
                "title":"VehicleFlySkillHandle","path_hash":"jOa_OQDa","markdown":"# VehicleFlySkillHandle\n\nFlight skill documentation."
            }}),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(format!("/user/docssvr/{endpoint}")))
            .and(body_json(request))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .expect(1)
            .mount(&server)
            .await;
    }

    let temp = tempfile::tempdir().unwrap();
    sync_api(
        Arc::new(oasis_skill_plus::ApiHttpClient::new(server.uri())),
        ApiSyncOptions {
            root_dir: temp.path().to_path_buf(),
            detail_concurrency: 2,
        },
        None,
    )
    .await
    .unwrap();

    let document = fs::read_to_string(
        temp.path()
            .join("docs/api/auto/VehicleSkill/VehicleFlySkillHandle.md"),
    )
    .unwrap();
    assert!(document.contains("Flight skill documentation."));
    let symbols = fs::read_to_string(temp.path().join("docs/api/symbol-index.tsv")).unwrap();
    assert!(symbols.contains("path_hash=jOa_OQDa"));
}

#[tokio::test]
async fn sync_all_reports_failed_documents_and_publishes_later_successes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let api = ApiSyncOptions::in_dir(root);
    let wiki = SyncOptions::in_dir(root);
    sync_api(Arc::new(ApiFixture), api.clone(), None).await.unwrap();
    sync_wiki(Arc::new(WikiFixture), wiki.clone(), None).await.unwrap();

    let server = MockServer::start().await;
    for (endpoint, request, response) in [
        (
            "GetTree",
            json!({"category":"api"}),
            json!({"code":0,"data":{"items":[
                {"type":"file","title":"UGCZoneListService","path_hash":"zone","path":"auto/Zone/UGCZoneListService.md"},
                {"type":"file","title":"Pawn","path_hash":"pawn","path":"api/auto/Pawn.md"},
                {"type":"file","title":"New","path_hash":"new","path":"api/auto/New.md"}
            ]}}),
        ),
        (
            "GetDocument",
            json!({"category":"api","path_hash":"zone"}),
            json!({"code":170004,"msg":"content not found"}),
        ),
        (
            "Search",
            json!({"repos":["api"],"query":"UGCZoneListService","page":1,"pageSize":20}),
            json!({"code":0,"data":{"apiResults":{"hits":[]}}}),
        ),
        (
            "GetDocument",
            json!({"category":"api","path_hash":"pawn"}),
            json!({"code":500,"msg":"API detail unavailable"}),
        ),
        (
            "GetDocument",
            json!({"category":"api","path_hash":"new"}),
            json!({"code":0,"data":{"title":"New","markdown":"# New API"}}),
        ),
        (
            "GetTree",
            json!({"category":"wiki"}),
            json!({"code":0,"data":{"items":[
                {"type":"file","title":"Hello","path_hash":"42"},
                {"type":"file","title":"Next","path_hash":"43"}
            ]}}),
        ),
        (
            "GetDocument",
            json!({"category":"wiki","path_hash":"42"}),
            json!({"code":500,"msg":"Wiki article unavailable"}),
        ),
        (
            "GetDocument",
            json!({"category":"wiki","path_hash":"43"}),
            json!({"code":0,"data":{"title":"Next","markdown":"# Next article"}}),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(format!("/user/docssvr/{endpoint}")))
            .and(body_json(request))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .expect(1)
            .mount(&server)
            .await;
    }

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_oasis-skill-plus"))
        .arg("sync-all")
        .arg("--root")
        .arg(root)
        .arg("--api-base-url")
        .arg(server.uri())
        .arg("--wiki-base-url")
        .arg(server.uri())
        .args(["--detail-concurrency", "1", "--article-concurrency", "1"])
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    println!("{stdout}");
    assert!(output.status.success(), "{:?}", String::from_utf8_lossy(&output.stderr));
    assert!(stdout.contains("3/3 (100%)"));
    assert!(stdout.contains("API 抓取失败的文档：2 篇"));
    assert!(stdout.contains("Wiki 抓取失败的文档：1 篇"));
    assert!(stdout.contains("170004"));
    assert!(stdout.contains("Wiki article unavailable"));
    assert!(stdout.contains("API detail unavailable"));

    let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
    assert_eq!(read("docs/api/auto/New.md"), "# New API");
    assert!(read("docs/api/auto/Pawn.md").contains("API 文档正文"));
    assert!(read("docs/wiki/Getting Started/42_Hello.md").contains("# Hello"));
    assert!(read("docs/wiki/43_Next.md").contains("# Next article"));
    for file in ["docs/api/api/000_索引.md", "docs/api/symbol-index.tsv"] {
        let text = read(file);
        assert!(text.contains("Pawn") && text.contains("New"));
        assert!(!text.contains("UGCZoneListService"));
    }
    let api_state = || serde_json::from_str::<ApiManifest>(&read(".oasis-sync/api-manifest.json")).unwrap();
    let wiki_state = || serde_json::from_str::<Manifest>(&read(".oasis-sync/manifest.json")).unwrap();
    let saved = api_state();
    assert_eq!(saved.families["api"].count, 2);
    assert_eq!(saved.failed_documents.len(), 2);
    assert!(saved.failed_documents.iter().any(|s| s.contains("UGCZoneListService.md")));
    assert!(saved.failed_documents.iter().all(|s| stdout.contains(s)));
    let saved = wiki_state();
    assert_eq!(saved.failed_documents.len(), 1);
    assert!(saved.failed_documents[0].contains("42_Hello.md"));
    assert!(stdout.contains(&saved.failed_documents[0]));

    sync_api(Arc::new(ApiFixture), api, None).await.unwrap();
    sync_wiki(Arc::new(WikiFixture), wiki, None).await.unwrap();
    assert!(api_state().failed_documents.is_empty());
    assert!(wiki_state().failed_documents.is_empty());
}

#[tokio::test]
async fn http_clients_validate_envelopes_and_encode_parameters() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/user/docssvr/GetTree"))
        .and(body_json(json!({"category":"wiki"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code":0,"msg":"","data":{"items":[{"type":"dir","name":"版本日志","path":"wiki/版本日志","path_hash":"","children":[{"type":"file","name":"1.39 Release Notes","title":"","path":"wiki/版本日志/1.39 Release Notes.md","path_hash":"oJFtAvFW","children":[]}]}]}})))
        .mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/user/docssvr/GetDocument"))
        .and(body_json(json!({"category":"wiki","path_hash":"oJFtAvFW"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code":0,"msg":"","data":{"title":"1.39 Release Notes","path_hash":"oJFtAvFW","markdown":"# 1.39 Release Notes\n"}})))
        .mount(&server).await;

    let client = oasis_skill_plus::WikiHttpClient::new(server.uri());
    let tree = client.fetch_category_tree().await.unwrap();
    assert_eq!(tree.tree[0]["children"][0]["name"], "1.39 Release Notes");
    let article = client.fetch_article("oJFtAvFW").await.unwrap();
    assert_eq!(article.title, "1.39 Release Notes");
    assert_eq!(article.body, "# 1.39 Release Notes\n");
    assert_eq!(DEFAULT_WIKI_BASE_URL, "https://developer.gp.qq.com");
    assert_eq!(DEFAULT_API_BASE_URL, "https://developer.gp.qq.com");
    Mock::given(method("POST"))
        .and(path("/user/docssvr/GetDocument"))
        .and(body_json(json!({"category":"wiki","path_hash":"missing"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"code":170004,"msg":"doc not found"})),
        )
        .mount(&server)
        .await;
    let error = client.fetch_article("missing").await.unwrap_err();
    assert!(error.downcast_ref::<MissingDocument>().is_some());
}
