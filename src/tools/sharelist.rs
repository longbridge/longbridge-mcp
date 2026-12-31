//! Community sharelist (shared stock list) tools.

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;

use crate::tools::support::http_client::{
    http_delete_value, http_get_tool, http_post_tool, http_post_value,
};
use crate::tools::support::parse;
use crate::tools::support::tolerant::{tolerant_option_u32, tolerant_vec_string};
use crate::tools::tool_json;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SharelistCountParam {
    /// Number of lists to return (default 20)
    #[serde(default, deserialize_with = "tolerant_option_u32")]
    #[schemars(range(min = 1, max = 1000))]
    pub count: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SharelistIdParam {
    /// Sharelist ID
    pub id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SharelistCreateParam {
    /// List name (also used as description if `description` is omitted).
    pub name: String,
    /// List description. Defaults to `name` when omitted.
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SharelistItemsParam {
    /// Sharelist ID
    pub id: String,
    /// Security symbols, e.g. ["AAPL.US", "700.HK"]
    #[serde(deserialize_with = "tolerant_vec_string")]
    #[schemars(extend("maxItems" = 500))]
    pub symbols: Vec<String>,
}

/// The result of a change to a sharelist's securities, built here rather than
/// passed through so it always validates against
/// `output::discovery::SharelistItemsResult`.
fn items_result(p: SharelistItemsParam, status: &str) -> Result<CallToolResult, McpError> {
    tool_json(&serde_json::json!({
        "id": p.id,
        "symbols": p.symbols,
        "status": status,
    }))
}

pub async fn sharelist_list(
    mctx: &crate::tools::McpContext,
    p: SharelistCountParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let size = p.count.unwrap_or(20).to_string();
    let params = [
        ("size", size.as_str()),
        ("self", "true"),
        ("subscription", "true"),
    ];
    http_get_tool(&client, "/v1/sharelists", &params).await
}

pub async fn sharelist_detail(
    mctx: &crate::tools::McpContext,
    p: SharelistIdParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let id = parse::path_segment("id", &p.id)?;
    let path = format!("/v1/sharelists/{id}");
    let params = [
        ("constituent", "true"),
        ("quote", "true"),
        ("subscription", "true"),
    ];
    http_get_tool(&client, &path, &params).await
}

pub async fn sharelist_create(
    mctx: &crate::tools::McpContext,
    p: SharelistCreateParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let desc = p.description.as_deref().unwrap_or(&p.name).to_string();
    let body = serde_json::json!({
        "name": p.name,
        "description": desc,
        "cover": "https://pub.pbkrs.com/files/202107/kaJSk6BsvPt6NJ3Q/sharelist_v1.png",
    });
    http_post_tool(&client, "/v1/sharelists", body).await
}

pub async fn sharelist_delete(
    mctx: &crate::tools::McpContext,
    p: SharelistIdParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let id = parse::path_segment("id", &p.id)?;
    let path = format!("/v1/sharelists/{id}");
    http_delete_value(&client, &path, serde_json::json!({})).await?;
    // Validates against `output::discovery::SharelistDeleteResult`.
    tool_json(&serde_json::json!({ "id": p.id, "status": "deleted" }))
}

pub async fn sharelist_add(
    mctx: &crate::tools::McpContext,
    p: SharelistItemsParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let id = parse::path_segment("id", &p.id)?;
    let path = format!("/v1/sharelists/{id}/items");
    let body = serde_json::json!({ "symbols": p.symbols.join(",") });
    http_post_value(&client, &path, body, None, &[], &[], &[]).await?;
    items_result(p, "added")
}

pub async fn sharelist_remove(
    mctx: &crate::tools::McpContext,
    p: SharelistItemsParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let id = parse::path_segment("id", &p.id)?;
    let path = format!("/v1/sharelists/{id}/items");
    let body = serde_json::json!({ "symbols": p.symbols.join(",") });
    http_delete_value(&client, &path, body).await?;
    items_result(p, "removed")
}

pub async fn sharelist_sort(
    mctx: &crate::tools::McpContext,
    p: SharelistItemsParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let id = parse::path_segment("id", &p.id)?;
    let path = format!("/v1/sharelists/{id}/items/sort");
    let body = serde_json::json!({ "symbols": p.symbols.join(",") });
    http_post_value(&client, &path, body, None, &[], &[], &[]).await?;
    items_result(p, "sorted")
}

pub async fn sharelist_popular(
    mctx: &crate::tools::McpContext,
    p: SharelistCountParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let size = p.count.unwrap_or(20).to_string();
    let params = [("size", size.as_str())];
    http_get_tool(&client, "/v1/sharelists/popular", &params).await
}
