//! SBOM tools and resources over an in-memory MCP transport.

use std::sync::Arc;

use async_trait::async_trait;
use infrazeug_core::Infra;
use infrazeug_mcp::{InfraExecutor, McpBuilder, ToolRun};
use infrazeug_sbom::Store;
use rmcp::model::{CallToolRequestParams, ReadResourceRequestParams, ResourceContents};
use rmcp::ServiceExt;
use serde_json::{json, Value};

struct NoExec;

#[async_trait]
impl InfraExecutor for NoExec {
    async fn run(&self, _infra: Infra) -> anyhow::Result<ToolRun> {
        anyhow::bail!("not used")
    }
}

fn args(v: Value) -> serde_json::Map<String, Value> {
    v.as_object().cloned().unwrap()
}

#[tokio::test]
async fn sbom_tools_and_resources_work_offline() -> anyhow::Result<()> {
    let base = std::env::temp_dir().join(format!("izmcp-sbom-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let store_dir = base.join("store");
    let cache_dir = base.join("cache");
    std::fs::create_dir_all(&cache_dir)?;

    // OSV points at a closed port. A network attempt would fail loudly or hang.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0")?;
        format!("http://{}", l.local_addr()?)
    };
    std::env::set_var("INFRAZEUG_OSV_URL", &closed);
    std::env::set_var("XDG_CACHE_HOME", &cache_dir);

    let golden = include_str!("../../infrazeug-sbom/tests/fixtures/golden.cdx.json");
    let store = Store::new(&store_dir);
    store.save("web", golden)?;

    let builder = McpBuilder::new(vec![])
        .with_executor(Arc::new(NoExec))
        .with_sbom_store(store);
    let (server_t, client_t) = tokio::io::duplex(1 << 16);
    let server = tokio::spawn(builder.serve(server_t));
    let client = ().serve(client_t).await?;

    let tools = client.list_all_tools().await?;
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(names.contains(&"sbom_query"), "{names:?}");
    assert!(names.contains(&"sbom_audit"), "{names:?}");

    let resources = client.list_all_resources().await?;
    let uris: Vec<&str> = resources.iter().map(|r| r.uri.as_ref()).collect();
    assert!(uris.contains(&"sbom://web/latest"), "{uris:?}");

    let doc = client
        .read_resource(ReadResourceRequestParams::new("sbom://web/latest"))
        .await?;
    let ResourceContents::TextResourceContents { text, .. } = &doc.contents[0] else {
        panic!("expected text resource");
    };
    let v: Value = serde_json::from_str(text)?;
    assert_eq!(v["bomFormat"], "CycloneDX");
    assert!(client
        .read_resource(ReadResourceRequestParams::new("sbom://nope/latest"))
        .await
        .is_err());

    // Query: every hit is from machine web; a bad type is invalid params.
    let q = client
        .call_tool(
            CallToolRequestParams::new("sbom_query").with_arguments(args(json!({
                "pattern": "*", "machine": "web", "type": "os"
            }))),
        )
        .await?;
    let hits = q.structured_content.unwrap()["hits"]
        .as_array()
        .unwrap()
        .clone();
    assert!(!hits.is_empty());
    assert!(hits
        .iter()
        .all(|h| h["machine"] == "web" && h["component"]["type"] == "os"));
    assert!(client
        .call_tool(
            CallToolRequestParams::new("sbom_query").with_arguments(args(json!({
                "pattern": "*", "type": "zip"
            })))
        )
        .await
        .is_err());

    // An expired suppression in ./.infrazeug/sbom-ignore.toml must reach the
    // caller as a warning in the audit JSON.
    let orig_cwd = std::env::current_dir()?;
    std::fs::create_dir_all(base.join(".infrazeug"))?;
    std::fs::write(
        base.join(".infrazeug/sbom-ignore.toml"),
        "[[ignore]]\nid = \"CVE-2000-0001\"\nreason = \"old\"\nexpires = \"2001-01-01\"\n",
    )?;
    std::env::set_current_dir(&base)?;
    // Audit with an empty cache and a dead OSV URL: unchecked, not an error.
    let a = client
        .call_tool(CallToolRequestParams::new("sbom_audit").with_arguments(args(json!({}))))
        .await?;
    assert_ne!(a.is_error, Some(true));
    let report = a.structured_content.unwrap();
    assert_eq!(report["offline"], true);
    std::env::set_current_dir(&orig_cwd)?;
    let warnings = report["warnings"].as_array().expect("warnings array");
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("expired")),
        "{warnings:?}"
    );
    let m = &report["machines"][0];
    assert_eq!(m["counts"]["active"], 0);
    let unchecked = m["unchecked"].as_array().unwrap();
    assert!(
        unchecked
            .iter()
            .any(|u| u["reason"].as_str().unwrap_or("").contains("offline")),
        "{unchecked:?}"
    );
    // The audit must not write a VEX side file or fill the cache.
    let vex = std::fs::read_dir(store_dir.join("web"))?
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().ends_with(".vex.json"));
    assert!(!vex);
    assert!(client
        .call_tool(
            CallToolRequestParams::new("sbom_audit").with_arguments(args(json!({
                "min_severity": "bogus"
            })))
        )
        .await
        .is_err());

    client.cancel().await?;
    let _ = server.await;
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}

#[tokio::test]
async fn sbom_without_store_reports_invalid_params() -> anyhow::Result<()> {
    let builder = McpBuilder::new(vec![]).with_executor(Arc::new(NoExec));
    let (server_t, client_t) = tokio::io::duplex(1 << 16);
    let server = tokio::spawn(builder.serve(server_t));
    let client = ().serve(client_t).await?;
    let uris: Vec<String> = client
        .list_all_resources()
        .await?
        .into_iter()
        .map(|r| r.uri.clone())
        .collect();
    assert!(!uris.iter().any(|u| u.starts_with("sbom://")));
    assert!(client
        .call_tool(CallToolRequestParams::new("sbom_audit").with_arguments(args(json!({}))))
        .await
        .is_err());
    client.cancel().await?;
    let _ = server.await;
    Ok(())
}
