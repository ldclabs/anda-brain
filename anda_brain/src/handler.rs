use crate::engine_memory::KipArgs;
use anda_engine::{memory::Conversation, unix_ms};
use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};
#[cfg(feature = "wiki")]
use http::StatusCode;
use ic_auth_types::ByteArrayB64;
use rand::Rng;
#[cfg(feature = "wiki")]
use serde::Deserialize;
use serde_json::json;

#[cfg(feature = "wiki")]
use crate::wiki::{
    WikiCommitInput, WikiError, WikiImportInput, WikiListDocsInput, WikiReadInput, WikiSearchInput,
    WikiSelector, WikiVerifyInput,
};
use crate::{
    agents::SELF_USER_ID,
    authz::{
        AuthzError, ReadTarget, check_cwt, credentialed, cwt_only, ensure_sharding, load_space,
        read_lenient,
    },
    payload::{
        Accept, AppBytes, AppError, AppPath, AppQuery, ContentType, HeaderVals, PayloadFormat,
        RpcResponse, StringOr,
    },
    space::{AppState, Space},
    types::*,
};
use std::sync::Arc;
mod conformance;
mod memory_interface;
#[cfg(feature = "autonomous")]
mod runtime;
pub use conformance::{
    post_conformance_capsule_import, post_conformance_host_control, post_conformance_kip,
    post_conformance_put_artifact, post_conformance_schema_closure,
};
pub use memory_interface::{
    get_memory_plan, get_memory_receipt, get_memory_source, post_memory, post_memory_source,
};
#[cfg(all(feature = "mcp", feature = "autonomous"))]
pub(crate) use runtime::runtime_error;
#[cfg(feature = "autonomous")]
pub use runtime::{get_attention, get_runtime_status, post_attention_response, post_outcome};

const SKILL_MARKDOWN: &str = include_str!("../SKILL.md");
const FAVICON: &[u8] = include_bytes!("../favicon.ico");
const APPLE_TOUCH_ICON: &[u8] = include_bytes!("../apple-touch-icon.webp");

pub async fn favicon() -> Response {
    Response::builder()
        .header("Content-Type", "image/x-icon")
        .body(FAVICON.into())
        .unwrap()
}

pub async fn apple_touch_icon() -> Response {
    Response::builder()
        .header("Content-Type", "image/webp")
        .body(APPLE_TOUCH_ICON.into())
        .unwrap()
}

pub async fn get_health(State(app): State<AppState>) -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "name": app.app_name,
        "version": app.app_version,
        "sharding": app.sharding,
    }))
}

pub async fn get_information(State(app): State<AppState>) -> impl IntoResponse {
    let info = json!({
        "name": app.app_name,
        "version": app.app_version,
        "sharding": app.sharding,
        // Every Space served here speaks the Memory Interface; its default
        // Space is the path segment of `POST /v1/{space_id}/memory`.
        "memory_interface": crate::memory_interface::descriptor_template(),
         "description": "Brain is a long-term memory system for LLM agents, providing persistent storage and retrieval of knowledge across interactions. It enables agents to remember facts, preferences, relationships, past events, and any other information that can be useful for answering questions and making decisions. Brain organizes memories in a structured way, allowing efficient search and recall based on natural language queries. By using Brain, agents can maintain context and continuity over time, improving their ability to assist users effectively.",
    });

    Json(info)
}

pub async fn get_skill(State(_app): State<AppState>) -> impl IntoResponse {
    ContentType::Markdown(true).response(SKILL_MARKDOWN)
}

/// Parses a body that has to be an object. A bare string is a 400 saying
/// `otherwise`.
pub(crate) fn parse_object<T: serde::de::DeserializeOwned>(
    ct: &PayloadFormat,
    body: &[u8],
    otherwise: &'static str,
) -> Result<T, AppError> {
    ct.parse_body(body)
        .map_err(AppError::bad_request)?
        .value()
        .map_err(|_| AppError::bad_request(otherwise))
}

/// The Space, for a caller whose credential can write to it.
async fn writable(
    app: &AppState,
    space_id: &str,
    token: &str,
    sharding: u32,
) -> Result<Arc<Space>, AuthzError> {
    let scope = TokenScope::Write;
    let (space, _) = credentialed(app, space_id, token, sharding, scope, unix_ms()).await?;
    Ok(space)
}

/// The Space, for a caller who manages it with a write CWT.
async fn manageable(
    app: &AppState,
    space_id: &str,
    token: &str,
    sharding: u32,
) -> Result<Arc<Space>, AuthzError> {
    let scope = TokenScope::Write;
    let (space, _) = cwt_only(app, space_id, token, sharding, scope, unix_ms()).await?;
    Ok(space)
}

/// GET /v1/{space_id}/info
pub async fn get_info(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let space = read_lenient(&app, &space_id, &token, sharding, unix_ms()).await?;

    let rt = space.get_info();
    Ok(ct.response(RpcResponse::success(rt)))
}

/// GET /v1/{space_id}/formation_status
pub async fn get_formation_status(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let space = read_lenient(&app, &space_id, &token, sharding, unix_ms()).await?;

    let rt = space.formation_status();
    Ok(ct.response(RpcResponse::success(rt)))
}

/// POST /v1/{space_id}/formation
pub async fn post_formation(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<Response, AppError> {
    ensure_sharding(&app, sharding)?;

    let input: StringOr<FormationInput> = ct.parse_body(&body).map_err(AppError::bad_request)?;

    let space = writable(&app, &space_id, &token, sharding).await?;

    // 使用匿名 caller 进行 ingestions 和 queries
    let rt = space
        .ingest(SELF_USER_ID, input)
        .await
        .map_err(AppError::service)?;
    match ct.response_type() {
        ContentType::Markdown(_) if !rt.content.is_empty() => {
            Ok(ct.response(rt.content).into_response())
        }
        // Formation queues work and answers with ids, not text: an empty
        // markdown body would drop the conversation id, so fall back to the
        // object form (serialized as pretty JSON text under markdown).
        ContentType::Markdown(_) => Ok(ct.response(rt).into_response()),
        _ => Ok(ct.response(RpcResponse::success(rt)).into_response()),
    }
}

/// Shared prelude for the two recall endpoints: parse, authorize
/// (PublicRead), and reject label-restricted tokens — RecallAgent's wiki
/// tools span all labels, so agentic recall needs an unrestricted token
/// (mirrors the /wiki/events guard).
async fn recall_prelude(
    app: &AppState,
    space_id: &str,
    token: &str,
    sharding: u32,
    ct: &PayloadFormat,
    body: &[u8],
) -> Result<(Arc<Space>, StringOr<RecallInput>), AppError> {
    ensure_sharding(app, sharding)?;

    let input: StringOr<RecallInput> = ct.parse_body(body).map_err(AppError::bad_request)?;

    let (space, _) = ReadTarget::Recall
        .admit(app, space_id, token, sharding, unix_ms())
        .await?;
    Ok((space, input))
}

/// POST /v1/{space_id}/recall
pub async fn post_recall(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    let (space, input) = recall_prelude(&app, &space_id, &token, sharding, &ct, &body).await?;

    // 使用固定的 caller 进行 ingestions 和 queries
    let rt = space
        .query(SELF_USER_ID, input)
        .await
        .map_err(AppError::service)?;
    match ct.response_type() {
        // SKILL.md: `Accept: text/markdown` returns the result's content
        // directly, not the RPC envelope as pretty-printed JSON.
        ContentType::Markdown(_) => Ok(ct.response(rt.content).into_response()),
        _ => Ok(ct.response(RpcResponse::success(rt)).into_response()),
    }
}

/// POST /v1/{space_id}/recall_structured
///
/// Recall with machine-readable provenance (memory evolution plan, M4):
/// answer + trace-derived memory citations + the model's self-reported
/// `found`/`uncertainty`, so callers can decide to assert, hedge, or ask.
pub async fn post_recall_structured(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    let (space, input) = recall_prelude(&app, &space_id, &token, sharding, &ct, &body).await?;

    let rt = space
        .query_structured(SELF_USER_ID, input)
        .await
        .map_err(AppError::service)?;
    match ct.response_type() {
        // Markdown negotiation returns the synthesized answer; the
        // structured provenance is JSON/CBOR-only by nature.
        ContentType::Markdown(_) => Ok(ct.response(rt.answer).into_response()),
        _ => Ok(ct.response(RpcResponse::success(rt)).into_response()),
    }
}

/// POST /v1/{space_id}/probe
///
/// Metamemory existence check (memory evolution plan, M5): LLM-free hybrid
/// search that tells the caller whether a full recall is worth paying for.
pub async fn post_probe(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    let input: StringOr<ProbeInput> = ct.parse_body(&body).map_err(AppError::bad_request)?;
    // A bare string body is the query itself.
    let input = match input {
        StringOr::String(query) => ProbeInput { query, limit: None },
        StringOr::Value(input) => input,
    };

    let space = read_lenient(&app, &space_id, &token, sharding, unix_ms()).await?;

    let rt = space
        .probe_memory(&input.query, input.limit)
        .await
        .map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// POST /v1/{space_id}/memory/pin
///
/// Pins/unpins a graph entity (memory evolution plan, M6); pinned memories
/// are exempt from disuse decay of memory strength.
pub async fn post_memory_pin(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    let input: MemoryPinInput = parse_object(&ct, &body, "expected a JSON object body")?;

    let space = writable(&app, &space_id, &token, sharding).await?;

    let updated = space
        .pin_memory(&input.entity, input.pinned)
        .await
        .map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(json!({
        "entity": input.entity,
        "pinned": input.pinned,
        "updated": updated,
    }))))
}

/// POST /v1/{space_id}/memory/forget
///
/// Privacy-grade deletion (memory evolution plan, M6). Run with
/// `dry_run: true` first; the report shows what would be removed.
pub async fn post_memory_forget(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    let input: MemoryForgetInput = parse_object(&ct, &body, "expected a JSON object body")?;

    let space = writable(&app, &space_id, &token, sharding).await?;

    let rt = space
        .forget_memory(input)
        .await
        .map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// GET /v1/{space_id}/memory_status
///
/// Memory observability snapshot (memory evolution plan, M12):
/// incrementally-maintained counters, derived rates, graph counts, and the
/// latest settlement/self-test/shadow reports.
pub async fn get_memory_status(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let space = read_lenient(&app, &space_id, &token, sharding, unix_ms()).await?;

    let rt = space.memory_status().await;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// GET /v1/{space_id}/memory/attention?attention_cursor=...&limit=...
///
/// Attention recall (KIP Memory Interface §4): the Watches that fired and the
/// Commitments Maintenance found due, after the cursor the caller kept.
/// Read-only, and an item grants nothing.
pub async fn get_memory_attention(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    AppQuery(input): AppQuery<AttentionRecallInput>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let space = read_lenient(&app, &space_id, &token, sharding, unix_ms()).await?;
    let rt = space
        .recall_attention(input)
        .await
        .map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// GET /v1/{space_id}/schema/drafts
///
/// The Space's draft vocabulary (Spec §20.16): every symbol Formation drafted,
/// its definition and, once promoted, the lineage it was promoted to.
pub async fn get_schema_drafts(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let space = read_lenient(&app, &space_id, &token, sharding, unix_ms()).await?;
    let rt = space.schema_drafts().await.map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// POST /v1/{space_id}/schema/promote
///
/// Promotes one draft symbol onto an installed package's symbol of the same
/// kind: a Schema migration, so it takes the management credential that
/// stands for `manage_schema` here. Formation and Maintenance can only draft
/// and propose.
pub async fn post_schema_promote(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    let (space, input): (_, PromoteDraftInput) =
        cwt_write_prelude(&app, &space_id, &token, sharding, &ct, &body, unix_ms()).await?;
    let rt = space
        .promote_draft_symbol(input)
        .await
        .map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// POST /v1/{space_id}/management/shadow_eval
///
/// On-demand shadow evaluation (memory evolution plan, M11): compares a
/// candidate memory policy against the current one on forked copies of the
/// space, replaying recent real recall queries. Expensive (LLM replays +
/// judging); management-scoped.
pub async fn post_shadow_eval(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    // Deliberately not `authorize()`: shadow_eval never loads the space here
    // (`run_shadow_eval` loads and forks it itself, with its own error
    // mapping), so only the management CWT gate applies.
    let _ = check_cwt(&app, &space_id, &token, TokenScope::Write, unix_ms())?;

    let input: ShadowEvalInput = parse_object(&ct, &body, "expected a JSON object body")?;

    let rt = app
        .run_shadow_eval(&space_id, input)
        .await
        .map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

// ─── Wiki ─────────────────────────────────────────────────────────────────────

#[cfg(feature = "wiki")]
fn wiki_error(err: WikiError) -> AppError {
    match &err {
        WikiError::Conflict { .. } => AppError {
            status: StatusCode::CONFLICT,
            message: err.to_string(),
            data: err.retry_data(),
        },
        WikiError::TooLarge { .. } => {
            AppError::with_status(StatusCode::PAYLOAD_TOO_LARGE, err.to_string())
        }
        WikiError::NotFound(_) => AppError::with_status(StatusCode::NOT_FOUND, err.to_string()),
        WikiError::Invalid(_) => AppError::with_status(StatusCode::BAD_REQUEST, err.to_string()),
        WikiError::Db(_) => {
            AppError::with_status(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
        }
    }
}

#[cfg(feature = "wiki")]
#[derive(Debug, Default, Deserialize)]
pub struct WikiPageQuery {
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[cfg(feature = "wiki")]
#[derive(Debug, Default, Deserialize)]
pub struct WikiDocsQuery {
    pub namespace: Option<String>,
    pub status: Option<String>,
    pub tag: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[cfg(feature = "wiki")]
#[derive(Debug, Default, Deserialize)]
pub struct WikiContentQuery {
    pub version: Option<u64>,
    pub anchor: Option<String>,
    pub start: Option<u64>,
    pub end: Option<u64>,
}

#[cfg(feature = "wiki")]
#[derive(Debug, Default, Deserialize)]
pub struct WikiEventsQuery {
    pub kind: Option<String>,
    pub doc_id: Option<u64>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

/// POST /v1/{space_id}/wiki/docs — commit (create or CAS update)
#[cfg(feature = "wiki")]
pub async fn post_wiki_commit(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    let input: StringOr<WikiCommitInput> = ct.parse_body(&body).map_err(AppError::bad_request)?;
    let input = match input {
        StringOr::String(content) => WikiCommitInput::from_markdown(content),
        StringOr::Value(input) => input,
    };

    let now_ms = unix_ms();
    let (space, caller) =
        credentialed(&app, &space_id, &token, sharding, TokenScope::Write, now_ms).await?;

    let actor = caller.actor();
    let rt = space
        .wiki
        .commit(actor, input, now_ms)
        .await
        .map_err(wiki_error)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// GET /v1/{space_id}/wiki/docs
#[cfg(feature = "wiki")]
pub async fn list_wiki_docs(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    AppQuery(q): AppQuery<WikiDocsQuery>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let (space, caller) = ReadTarget::Scoped
        .admit(&app, &space_id, &token, sharding, unix_ms())
        .await?;
    let access = caller.wiki_access();

    let rt = space
        .wiki
        .list_docs_scoped(
            &access,
            WikiListDocsInput {
                namespace: q.namespace,
                status: q.status,
                tag: q.tag,
                cursor: q.cursor,
                limit: q.limit,
            },
        )
        .await
        .map_err(wiki_error)?;
    Ok(ct.response(RpcResponse {
        result: Some(rt.docs),
        error: None,
        next_cursor: rt.next_cursor,
    }))
}

/// GET /v1/{space_id}/wiki/docs/{doc_id} — metadata + TOC
#[cfg(feature = "wiki")]
pub async fn get_wiki_doc(
    State(app): State<AppState>,
    AppPath((space_id, doc_id)): AppPath<(String, u64)>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let now_ms = unix_ms();
    let (space, caller) = ReadTarget::Scoped
        .admit(&app, &space_id, &token, sharding, now_ms)
        .await?;
    let access = caller.wiki_access();

    let (doc, toc) = space
        .wiki
        .document_scoped(&access, doc_id, now_ms)
        .await
        .map_err(wiki_error)?;
    Ok(ct.response(RpcResponse::success(json!({
        "doc": doc,
        "toc": toc,
    }))))
}

/// GET /v1/{space_id}/wiki/docs/{doc_id}/content
///
/// `?anchor=` reads one section, `?start=&end=` a byte range, neither reads
/// the bounded full text; `?version=` time-travels.
#[cfg(feature = "wiki")]
pub async fn get_wiki_content(
    State(app): State<AppState>,
    AppPath((space_id, doc_id)): AppPath<(String, u64)>,
    AppQuery(q): AppQuery<WikiContentQuery>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let now_ms = unix_ms();
    let (space, caller) = ReadTarget::Scoped
        .admit(&app, &space_id, &token, sharding, now_ms)
        .await?;
    let access = caller.wiki_access();

    let selector = if let Some(anchor) = q.anchor {
        WikiSelector::Section { anchor }
    } else if let (Some(start), Some(end)) = (q.start, q.end) {
        WikiSelector::Range { start, end }
    } else {
        WikiSelector::Full
    };
    let rt = space
        .wiki
        .read_scoped(
            &access,
            WikiReadInput {
                doc_id,
                version: q.version,
                selector,
            },
            now_ms,
        )
        .await
        .map_err(wiki_error)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// GET /v1/{space_id}/wiki/docs/{doc_id}/versions
#[cfg(feature = "wiki")]
pub async fn list_wiki_versions(
    State(app): State<AppState>,
    AppPath((space_id, doc_id)): AppPath<(String, u64)>,
    AppQuery(pg): AppQuery<WikiPageQuery>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let (space, caller) = ReadTarget::Scoped
        .admit(&app, &space_id, &token, sharding, unix_ms())
        .await?;
    let access = caller.wiki_access();

    let rt = space
        .wiki
        .list_versions_scoped(&access, doc_id, pg.cursor, pg.limit)
        .await
        .map_err(wiki_error)?;
    Ok(ct.response(RpcResponse {
        result: Some(rt.versions),
        error: None,
        next_cursor: rt.next_cursor,
    }))
}

/// POST /v1/{space_id}/wiki/docs/{doc_id}/archive
#[cfg(feature = "wiki")]
pub async fn post_wiki_archive(
    State(app): State<AppState>,
    AppPath((space_id, doc_id)): AppPath<(String, u64)>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    wiki_set_archived(app, space_id, doc_id, ct, token, sharding, true).await
}

/// POST /v1/{space_id}/wiki/docs/{doc_id}/restore
#[cfg(feature = "wiki")]
pub async fn post_wiki_restore(
    State(app): State<AppState>,
    AppPath((space_id, doc_id)): AppPath<(String, u64)>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    wiki_set_archived(app, space_id, doc_id, ct, token, sharding, false).await
}

#[cfg(feature = "wiki")]
async fn wiki_set_archived(
    app: AppState,
    space_id: String,
    doc_id: u64,
    ct: PayloadFormat,
    token: String,
    sharding: u32,
    archive: bool,
) -> Result<Response, AppError> {
    let now_ms = unix_ms();
    let (space, caller) =
        credentialed(&app, &space_id, &token, sharding, TokenScope::Write, now_ms).await?;

    let actor = caller.actor();
    let rt = if archive {
        space.wiki.archive(actor, doc_id, now_ms).await
    } else {
        space.wiki.restore(actor, doc_id, now_ms).await
    }
    .map_err(wiki_error)?;
    Ok(ct.response(RpcResponse::success(rt)).into_response())
}

/// POST /v1/{space_id}/wiki/search
#[cfg(feature = "wiki")]
pub async fn post_wiki_search(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    let input: StringOr<WikiSearchInput> = ct.parse_body(&body).map_err(AppError::bad_request)?;
    let input = match input {
        StringOr::String(query) => WikiSearchInput::from_query(query),
        StringOr::Value(input) => input,
    };

    let now_ms = unix_ms();
    let (space, caller) = ReadTarget::Scoped
        .admit(&app, &space_id, &token, sharding, now_ms)
        .await?;
    let access = caller.wiki_access();

    let rt = space
        .wiki
        .search_scoped(&access, input, now_ms)
        .await
        .map_err(wiki_error)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// POST /v1/{space_id}/wiki/verify — citation verification
#[cfg(feature = "wiki")]
pub async fn post_wiki_verify(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    let input: StringOr<WikiVerifyInput> = ct.parse_body(&body).map_err(AppError::bad_request)?;
    let input = match input {
        StringOr::String(uri) => WikiVerifyInput {
            uri: Some(uri),
            ..Default::default()
        },
        StringOr::Value(input) => input,
    };

    let now_ms = unix_ms();
    let (space, caller) = ReadTarget::Scoped
        .admit(&app, &space_id, &token, sharding, now_ms)
        .await?;
    let access = caller.wiki_access();
    let rt = space
        .wiki
        .verify_scoped(&access, input, now_ms)
        .await
        .map_err(wiki_error)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// GET /v1/{space_id}/wiki/events
#[cfg(feature = "wiki")]
pub async fn list_wiki_events(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    AppQuery(q): AppQuery<WikiEventsQuery>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let (space, _) = ReadTarget::WikiEvents
        .admit(&app, &space_id, &token, sharding, unix_ms())
        .await?;

    let rt = space
        .wiki
        .list_events(q.kind, q.doc_id, q.cursor, q.limit)
        .await
        .map_err(wiki_error)?;
    Ok(ct.response(RpcResponse {
        result: Some(rt.events),
        error: None,
        next_cursor: rt.next_cursor,
    }))
}

#[cfg(feature = "wiki")]
#[derive(Debug, Default, Deserialize)]
pub struct WikiExportQuery {
    pub namespace: Option<String>,
}

/// POST /v1/{space_id}/wiki/import — OKF bundle import (requires All scope)
#[cfg(feature = "wiki")]
pub async fn post_wiki_import(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    let input: StringOr<WikiImportInput> = ct.parse_body(&body).map_err(AppError::bad_request)?;
    let StringOr::Value(input) = input else {
        return Err(AppError::bad_request(
            "wiki import expects a structured bundle body",
        ));
    };

    let now_ms = unix_ms();
    let (space, caller) =
        credentialed(&app, &space_id, &token, sharding, TokenScope::All, now_ms).await?;

    let actor = caller.actor();
    let rt = space
        .wiki
        .import_bundle(actor, input, now_ms)
        .await
        .map_err(wiki_error)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// GET /v1/{space_id}/wiki/export?namespace= — OKF bundle export (requires All scope)
#[cfg(feature = "wiki")]
pub async fn get_wiki_export(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    AppQuery(q): AppQuery<WikiExportQuery>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let now_ms = unix_ms();
    let (space, caller) =
        credentialed(&app, &space_id, &token, sharding, TokenScope::All, now_ms).await?;

    let actor = caller.actor();
    let rt = space
        .wiki
        .export_bundle(actor, q.namespace, now_ms)
        .await
        .map_err(wiki_error)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// POST /v1/{space_id}/wiki/digest — distill pending wiki versions into the
/// Cognitive Nexus (requires the space to have wiki_digest enabled)
#[cfg(feature = "wiki")]
pub async fn post_wiki_digest(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let space = writable(&app, &space_id, &token, sharding).await?;

    let rt = space
        .run_wiki_digest(SELF_USER_ID)
        .await
        .map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// POST /v1/{space_id}/maintenance
pub async fn post_maintenance(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    let input: MaintenanceInput = parse_object(&ct, &body, "invalid input")?;

    let space = writable(&app, &space_id, &token, sharding).await?;

    if space.is_processing() {
        return Err(AppError::service(crate::unavailable::Unavailable::Busy(
            "Formation or Maintenance is processing, cannot start maintenance. It will automatically start after some time when the current formation/maintenance is finished.",
        )));
    }

    let rt = space
        .maintenance(SELF_USER_ID, input)
        .await
        .map_err(AppError::service)?;

    Ok(ct.response(RpcResponse::success(rt)))
}

/// POST /v1/{space_id}/execute_kip_readonly
pub async fn execute_kip_readonly(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    // The model-facing argument shape, not the wire envelope: a caller sends
    // `{"command": "..."}` or an `operations` batch, and the protocol tag,
    // nested `options.dry_run` and rejection of unknown fields are the
    // envelope's business rather than every client's. A bare string body is
    // read as one command.
    let input: StringOr<KipArgs> = ct.parse_body(&body).map_err(AppError::bad_request)?;
    let input = match input {
        StringOr::Value(args) => args,
        StringOr::String(command) => KipArgs {
            command: Some(command),
            ..Default::default()
        },
    };
    let input = input.into_request().map_err(AppError::bad_request)?;

    let space = read_lenient(&app, &space_id, &token, sharding, unix_ms()).await?;

    let rt = space
        .execute_kip_readonly(input)
        .await
        .map_err(AppError::service)?;

    Ok(ct.response(rt))
}

/// POST /v1/{space_id}/get_or_init_user
pub async fn get_or_init_user(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    let input: GetOrInitUserInput = parse_object(&ct, &body, "invalid input")?;

    let space = writable(&app, &space_id, &token, sharding).await?;

    // anda_cognitive_nexus::entity::Concept
    let concept = space
        .formation
        .get_or_init_counterparty(input.user, input.name)
        .await
        .map_err(AppError::service)?;

    Ok(ct.response(RpcResponse::success(concept)))
}

/// Shared implementation of the two conversation-read routes: identical
/// sharding check, authorization, collection guard (the delta view exposes
/// the same unrestricted runner history), and lookup — only the response
/// shape differs at the call sites.
async fn load_authorized_conversation(
    app: &AppState,
    space_id: &str,
    conversation_id: &str,
    collection: Option<String>,
    token: &str,
    sharding: u32,
) -> Result<Conversation, AppError> {
    ensure_sharding(app, sharding)?;
    let conversation_id: u64 = conversation_id
        .parse()
        .map_err(|_| AppError::bad_request("invalid conversation_id"))?;

    let (space, _) = ReadTarget::conversation(collection.as_deref())
        .admit(app, space_id, token, sharding, unix_ms())
        .await?;

    space
        .get_conversation(collection, conversation_id)
        .await
        .map_err(AppError::service)
}

/// GET /v1/{space_id}/conversations/{conversation_id}
pub async fn get_conversation(
    State(app): State<AppState>,
    AppPath((space_id, conversation_id)): AppPath<(String, String)>,
    AppQuery(dq): AppQuery<ConversationDeltaQuery>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let rt = load_authorized_conversation(
        &app,
        &space_id,
        &conversation_id,
        dq.collection,
        &token,
        sharding,
    )
    .await?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// GET /v1/{space_id}/conversations/{conversation_id}/delta
pub async fn get_conversation_delta(
    State(app): State<AppState>,
    AppPath((space_id, conversation_id)): AppPath<(String, String)>,
    AppQuery(dq): AppQuery<ConversationDeltaQuery>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let rt = load_authorized_conversation(
        &app,
        &space_id,
        &conversation_id,
        dq.collection,
        &token,
        sharding,
    )
    .await?;
    Ok(ct.response(RpcResponse::success(rt.into_delta(
        dq.messages_offset.unwrap_or_default(),
        dq.artifacts_offset.unwrap_or_default(),
    ))))
}

/// GET /v1/{space_id}/conversations
pub async fn list_conversations(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    AppQuery(pg): AppQuery<Pagination>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let (space, _) = ReadTarget::conversation(pg.collection.as_deref())
        .admit(&app, &space_id, &token, sharding, unix_ms())
        .await?;

    let rt = space
        .list_conversations(pg.collection, pg.cursor, pg.limit)
        .await
        .map_err(AppError::service)?;

    Ok(ct.response(RpcResponse {
        result: Some(rt.0),
        error: None,
        next_cursor: rt.1,
    }))
}

/* ===== User management API ===== */

/// GET /v1/{space_id}/management/space_tokens
pub async fn list_space_tokens(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let space = manageable(&app, &space_id, &token, sharding).await?;

    let rt = space.list_space_tokens().map_err(AppError::bad_request)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// POST /v1/{space_id}/management/add_space_token
pub async fn add_space_token(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    ensure_sharding(&app, sharding)?;

    let input: AddSpaceTokenInput = parse_object(&ct, &body, "invalid input")?;

    // Minting must not escalate: an All-scoped space token unlocks endpoints
    // (wiki export/import) that a Write CWT holder cannot call itself, so
    // minting one requires an All-scoped CWT.
    let required = if input.scope == TokenScope::All {
        TokenScope::All
    } else {
        TokenScope::Write
    };
    let now_ms = unix_ms();
    let (space, _caller) = cwt_only(&app, &space_id, &token, sharding, required, now_ms).await?;

    let mut data: [u8; 20] = [0; 20];
    rand::rng().fill_bytes(&mut data);
    let token = format!("ST{}", ByteArrayB64(data));
    let rt = space
        .add_space_token(token.clone(), input, now_ms)
        .await
        .map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// Shared prelude for the CWT-only write-management endpoints
/// (`revoke_space_token`, `update_space`, `restart_formation`,
/// `update_byok`). Deliberately `check_cwt` + body parse + `load_space`
/// instead of `authorize()`: the body parse sits between them historically,
/// and that error precedence must not change.
async fn cwt_write_prelude<T: serde::de::DeserializeOwned>(
    app: &AppState,
    space_id: &str,
    token: &str,
    sharding: u32,
    ct: &PayloadFormat,
    body: &[u8],
    now_ms: u64,
) -> Result<(Arc<Space>, T), AppError> {
    ensure_sharding(app, sharding)?;

    let _ = check_cwt(app, space_id, token, TokenScope::Write, now_ms)?;

    let input: T = parse_object(ct, body, "invalid input")?;

    let space = load_space(app, space_id).await?;
    Ok((space, input))
}

/// POST /v1/{space_id}/management/revoke_space_token
pub async fn revoke_space_token(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    let (space, input): (_, RevokeSpaceTokenInput) =
        cwt_write_prelude(&app, &space_id, &token, sharding, &ct, &body, unix_ms()).await?;

    // Revoke by full token value, or by unique name for managers who did
    // not save the value at mint time (list_space_tokens only shows a
    // prefix).
    let rt = match input.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() && input.token.is_empty() => space
            .revoke_space_token_by_name(name)
            .await
            .map_err(AppError::service)?,
        _ => space
            .revoke_space_token(&input.token)
            .await
            .map_err(AppError::service)?,
    };
    Ok(ct.response(RpcResponse::success(rt)))
}

/// PATCH /v1/{space_id}/management/update_space
pub async fn update_space(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    let now_ms = unix_ms();
    let (space, input): (_, UpdateSpaceInput) =
        cwt_write_prelude(&app, &space_id, &token, sharding, &ct, &body, now_ms).await?;

    space.update(input).await.map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(true)))
}

/// PATCH /v1/{space_id}/management/restart_formation
pub async fn restart_formation(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    let (space, input): (_, FormationRestartInput) =
        cwt_write_prelude(&app, &space_id, &token, sharding, &ct, &body, unix_ms()).await?;

    space
        .restart_formation(SELF_USER_ID, input.conversation)
        .await
        .map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(true)))
}

/// GET /v1/{space_id}/management/space_byok
pub async fn get_byok(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let space = manageable(&app, &space_id, &token, sharding).await?;

    let byok = space.get_byok().map(ModelConfig::masked);
    Ok(ct.response(RpcResponse::success(byok)))
}

/// PATCH /v1/{space_id}/management/space_byok
pub async fn update_byok(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    let (space, input): (_, ModelConfig) =
        cwt_write_prelude(&app, &space_id, &token, sharding, &ct, &body, unix_ms()).await?;

    space.update_byok(input).await.map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(true)))
}

/* ===== Admin API ===== */

/// POST /admin/create_space
pub async fn create_space(
    State(app): State<AppState>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    let now_ms = unix_ms();
    let token = app
        .check_admin(&token, "*", TokenScope::Write, now_ms)
        .map_err(|_| AppError::unauthorized())?;

    let input: CreateOrUpdateSpaceInput = parse_object(&ct, &body, "invalid input")?;

    ensure_sharding(&app, sharding)?;

    let rt = app
        .admin_create_space(token.user, input.user, input.space_id, input.tier, now_ms)
        .await
        .map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

/// POST /admin/{space_id}/update_space_tier
pub async fn update_space_tier(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    let now_ms = unix_ms();
    let _ = app
        .check_admin(&token, "*", TokenScope::Write, now_ms)
        .map_err(|_| AppError::unauthorized())?;

    let input: CreateOrUpdateSpaceInput = parse_object(&ct, &body, "invalid input")?;

    ensure_sharding(&app, sharding)?;

    if input.space_id != space_id {
        return Err(AppError::bad_request(format!(
            "space_id in path {} does not match space_id in body {}",
            space_id, input.space_id
        )));
    }

    // `authz::load_space` classifies the failure: unknown space is 404,
    // anything else 500 — same as every other space endpoint.
    let space = load_space(&app, &input.space_id).await?;

    let rt = space
        .admin_update_tier(input.tier, now_ms)
        .await
        .map_err(AppError::service)?;
    Ok(ct.response(RpcResponse::success(rt)))
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "wiki")]
    use super::{
        WikiContentQuery, WikiEventsQuery, WikiExportQuery, get_wiki_content, get_wiki_doc,
        get_wiki_export, list_wiki_events, post_wiki_commit, post_wiki_import, post_wiki_search,
        post_wiki_verify,
    };
    use super::{
        add_space_token, apple_touch_icon, create_space, execute_kip_readonly, favicon, get_byok,
        get_conversation, get_conversation_delta, get_formation_status, get_health, get_info,
        get_information, get_memory_status, get_or_init_user, get_skill, list_conversations,
        list_space_tokens, post_formation, post_maintenance, post_memory_forget, post_memory_pin,
        post_probe, post_recall, post_recall_structured, post_shadow_eval, restart_formation,
        revoke_space_token, update_byok, update_space, update_space_tier,
    };
    use crate::{
        agents::SELF_USER_ID,
        payload::{Accept, AppBytes, AppError, AppPath, AppQuery, HeaderVals, PayloadFormat},
        space::AppState,
        testkit::{
            app_state_core, create_loaded_space, models_with_completer, signed_token, signing_key,
        },
        types::{
            AddSpaceTokenInput, ConversationDeltaQuery, CreateOrUpdateSpaceInput, FormationInput,
            FormationRestartInput, GetOrInitUserInput, InputContext, MaintenanceInput,
            MaintenanceScope, ModelConfig, Pagination, RecallInput, RevokeSpaceTokenInput,
            TokenScope, UpdateSpaceInput,
        },
    };
    use anda_core::{Message, Principal};
    use anda_engine::{
        memory::{Conversation, ConversationRef, ConversationStatus},
        unix_ms,
    };
    use axum::{
        body::{Bytes, to_bytes},
        extract::State,
        http::{HeaderMap, StatusCode, header},
        response::{IntoResponse, Response},
    };
    use ed25519_dalek::{SigningKey, VerifyingKey};
    use serde::Serialize;
    use serde_json::{Value, json};

    fn final_completer() -> crate::testkit::StaticCompleter {
        crate::testkit::StaticCompleter {
            model: "handler-test-model",
            content: "handler done",
            history_prefix: Some("handler processed"),
        }
    }

    fn test_app_state(name: &str, sharding: u32) -> AppState {
        test_app_state_with_pubkeys(name, sharding, vec![])
    }

    fn test_app_state_with_auth_enabled(name: &str, sharding: u32) -> AppState {
        let mut bytes = [0x66; 32];
        bytes[0] = 0x58;
        let key = VerifyingKey::from_bytes(&bytes).unwrap();
        test_app_state_with_pubkeys(name, sharding, vec![key])
    }

    fn test_app_state_with_signing_key(
        name: &str,
        sharding: u32,
        signing_key: &SigningKey,
    ) -> AppState {
        test_app_state_with_pubkeys(name, sharding, vec![signing_key.verifying_key()])
    }

    fn test_app_state_with_pubkeys(
        name: &str,
        sharding: u32,
        pubkeys: Vec<VerifyingKey>,
    ) -> AppState {
        app_state_core(
            name,
            models_with_completer(final_completer()),
            pubkeys,
            "test-version",
            sharding,
        )
    }

    fn accept_from_headers(
        accept: Option<&str>,
        content_type: Option<&str>,
        lang: Option<&str>,
    ) -> Accept {
        let mut headers = HeaderMap::new();
        if let Some(value) = accept {
            headers.insert(header::ACCEPT, value.parse().unwrap());
        }
        if let Some(value) = content_type {
            headers.insert(header::CONTENT_TYPE, value.parse().unwrap());
        }
        if let Some(value) = lang {
            headers.insert(header::ACCEPT_LANGUAGE, value.parse().unwrap());
        }

        let is_cn = lang
            .map(|value| value.to_ascii_lowercase().contains("zh"))
            .unwrap_or(false);
        Accept(PayloadFormat::from_headers(&headers), is_cn)
    }

    fn accept_json() -> Accept {
        accept_from_headers(Some("application/json"), Some("application/json"), None)
    }

    fn headers(app: &AppState) -> HeaderVals {
        HeaderVals(String::new(), app.sharding)
    }

    fn json_bytes<T: Serialize>(value: &T) -> AppBytes {
        AppBytes(Bytes::from(serde_json::to_vec(value).unwrap()))
    }

    async fn response_text(response: Response) -> String {
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    async fn response_json(response: Response) -> Value {
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Waits for background formation and maintenance to finish.
    async fn wait_until_idle(space: &crate::space::Space) {
        for _ in 0..500 {
            if !space.is_processing() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the space is still processing after 5 s");
    }

    async fn ok_json<T: IntoResponse>(result: Result<T, AppError>) -> Value {
        match result {
            Ok(value) => {
                let response = value.into_response();
                assert_eq!(response.status(), StatusCode::OK);
                response_json(response).await
            }
            Err(err) => panic!("unexpected error: {}", err.message),
        }
    }

    async fn err_json<T: IntoResponse>(result: Result<T, AppError>, status: StatusCode) -> Value {
        match result {
            Ok(_) => panic!("expected handler error"),
            Err(err) => {
                let response = err.into_response();
                assert_eq!(response.status(), status);
                response_json(response).await
            }
        }
    }

    #[cfg(feature = "wiki")]
    #[test]
    fn wiki_read_access_resolves_the_three_caller_states() {
        use crate::authz::Caller;
        use crate::types::{CWToken, SpaceToken};

        let caller = |cwt, st| Caller { cwt, st };

        // CWT holder: unrestricted, actor is the user principal.
        let access = caller(
            Some(CWToken {
                user: SELF_USER_ID,
                audience: "sp".to_string(),
                scope: TokenScope::Read,
            }),
            None,
        )
        .wiki_access();
        assert!(access.labels.is_none());
        assert_eq!(access.actor, SELF_USER_ID.to_string());

        // Labeled space token: restricted to unlabeled + granted labels.
        let access = caller(
            None,
            Some(SpaceToken {
                name: "auditor".to_string(),
                labels: Some(vec!["hr".to_string()]),
                ..Default::default()
            }),
        )
        .wiki_access();
        assert_eq!(access.labels, Some(vec!["hr".to_string()]));
        assert_eq!(access.actor, "st:auditor");

        // Label-less space token: unrestricted, stable audit identity even
        // without a name.
        let access = caller(None, Some(SpaceToken::default())).wiki_access();
        assert!(access.labels.is_none());
        assert_eq!(access.actor, "st:unnamed");

        // Anonymous public-space reader: unlabeled content only (P0-1).
        let access = caller(None, None).wiki_access();
        assert_eq!(access.labels, Some(Vec::new()));
    }

    #[tokio::test]
    async fn static_and_information_handlers_return_expected_formats() {
        let app = test_app_state("handler_static", 9);

        let favicon = favicon().await;
        assert_eq!(favicon.status(), StatusCode::OK);
        assert_eq!(
            favicon.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/x-icon"
        );

        let icon = apple_touch_icon().await;
        assert_eq!(icon.status(), StatusCode::OK);
        assert_eq!(
            icon.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/webp"
        );

        let health = get_health(State(app.clone())).await.into_response();
        assert_eq!(health.status(), StatusCode::OK);
        let health = response_json(health).await;
        assert_eq!(health["status"], "ok");
        assert_eq!(health["name"], "anda_brain");
        assert_eq!(health["version"], "test-version");
        assert_eq!(health["sharding"], 9);

        let info = get_information(State(app.clone())).await.into_response();
        let info = response_json(info).await;
        assert_eq!(info["name"], "anda_brain");
        assert_eq!(info["version"], "test-version");
        assert_eq!(info["sharding"], 9);

        let skill = get_skill(State(app)).await.into_response();
        assert_eq!(
            skill.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/markdown; charset=utf-8"
        );
        let skill_text = response_text(skill).await;
        assert!(skill_text.contains("Anda Brain"));
    }

    #[tokio::test]
    async fn admin_and_management_handlers_cover_space_lifecycle() {
        let app = test_app_state("handler_lifecycle", 3);
        let owner = Principal::from_slice(&[11]);
        let space_id = "handler_lifecycle_space".to_string();
        let create_input = CreateOrUpdateSpaceInput {
            user: owner,
            space_id: space_id.clone(),
            tier: 2,
        };

        let created = ok_json(
            create_space(
                State(app.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&create_input),
            )
            .await,
        )
        .await;
        assert_eq!(created["result"]["id"], space_id);
        assert_eq!(created["result"]["owner"], owner.to_string());

        let info = ok_json(
            get_info(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
            )
            .await,
        )
        .await;
        assert_eq!(info["result"]["tier"]["tier"], 2);

        let update_input = UpdateSpaceInput {
            name: Some("Handler Brain".to_string()),
            description: Some("handler coverage".to_string()),
            public: Some(true),
            ..Default::default()
        };
        let updated = ok_json(
            update_space(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&update_input),
            )
            .await,
        )
        .await;
        assert_eq!(updated["result"], true);

        let info = ok_json(
            get_info(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                HeaderVals("not-a-token".to_string(), app.sharding),
            )
            .await,
        )
        .await;
        assert_eq!(info["result"]["name"], "Handler Brain");
        assert_eq!(info["result"]["public"], true);

        let status = ok_json(
            get_formation_status(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
            )
            .await,
        )
        .await;
        assert_eq!(status["result"]["id"], space_id);
        assert_eq!(status["result"]["formation_processing"], false);

        let byok = ModelConfig {
            family: "openai".to_string(),
            model: "handler-model".to_string(),
            api_base: "https://api.example.test".to_string(),
            api_key: "test-key".to_string(),
            ..Default::default()
        };
        let byok_updated = ok_json(
            update_byok(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&byok),
            )
            .await,
        )
        .await;
        assert_eq!(byok_updated["result"], true);

        let byok_result = ok_json(
            get_byok(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
            )
            .await,
        )
        .await;
        assert_eq!(byok_result["result"]["model"], "handler-model");

        let token_input = AddSpaceTokenInput {
            scope: TokenScope::Read,
            name: "reader".to_string(),
            expires_at: None,
            labels: None,
        };
        let added = ok_json(
            add_space_token(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&token_input),
            )
            .await,
        )
        .await;
        let space_token = added["result"]["token"].as_str().unwrap().to_string();
        assert!(space_token.starts_with("ST"));

        let tokens = ok_json(
            list_space_tokens(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
            )
            .await,
        )
        .await;
        assert_eq!(tokens["result"].as_array().unwrap().len(), 1);

        let revoked = ok_json(
            revoke_space_token(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&RevokeSpaceTokenInput {
                    token: space_token,
                    name: None,
                }),
            )
            .await,
        )
        .await;
        assert_eq!(revoked["result"], true);

        let mismatched_tier = err_json(
            update_space_tier(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&CreateOrUpdateSpaceInput {
                    user: owner,
                    space_id: "other_space".to_string(),
                    tier: 4,
                }),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(
            mismatched_tier["error"]["message"]
                .as_str()
                .unwrap()
                .contains("does not match")
        );

        let tier = ok_json(
            update_space_tier(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&CreateOrUpdateSpaceInput {
                    user: owner,
                    space_id: space_id.clone(),
                    tier: 4,
                }),
            )
            .await,
        )
        .await;
        assert_eq!(tier["result"]["tier"], 4);

        let sharding_err = err_json(
            get_info(
                State(app),
                AppPath(space_id),
                accept_json(),
                HeaderVals(String::new(), 99),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(
            sharding_err["error"]["message"]
                .as_str()
                .unwrap()
                .contains("does not match")
        );
    }

    #[tokio::test]
    async fn management_secret_handlers_require_write_cwt() {
        let signing_key = signing_key(7);
        let app = test_app_state_with_signing_key("handler_secret_scope", 0, &signing_key);
        let space_id = "handler_secret_scope_space";
        let space = create_loaded_space(&app, space_id).await;
        space
            .update_byok(ModelConfig {
                family: "openai".to_string(),
                model: "handler-secret-model".to_string(),
                api_base: "https://api.example.test".to_string(),
                api_key: "handler-secret-key".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        space
            .add_space_token(
                "SThandler-secret-token".to_string(),
                AddSpaceTokenInput {
                    scope: TokenScope::Write,
                    name: "writer".to_string(),
                    expires_at: None,
                    labels: None,
                },
                unix_ms(),
            )
            .await
            .unwrap();

        let read_cwt = signed_token(&signing_key, SELF_USER_ID, space_id, "read");
        let write_cwt = signed_token(&signing_key, SELF_USER_ID, space_id, "write");

        let byok_denied = err_json(
            get_byok(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(read_cwt.clone(), 0),
            )
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;
        assert_eq!(
            byok_denied["error"]["message"].as_str(),
            Some("authentication failed")
        );

        let tokens_denied = err_json(
            list_space_tokens(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(read_cwt, 0),
            )
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;
        assert_eq!(
            tokens_denied["error"]["message"].as_str(),
            Some("authentication failed")
        );

        let byok = ok_json(
            get_byok(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(write_cwt.clone(), 0),
            )
            .await,
        )
        .await;
        assert_eq!(byok["result"]["api_key"], "****-key");

        let tokens = ok_json(
            list_space_tokens(
                State(app),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(write_cwt, 0),
            )
            .await,
        )
        .await;
        // The listing must never echo the full token value (a Write-scoped
        // manager could otherwise harvest other callers' credentials); it
        // shows a display prefix only.
        assert_eq!(tokens["result"][0]["token"], "SThandle…");
        assert_ne!(tokens["result"][0]["token"], "SThandler-secret-token");
    }

    #[tokio::test]
    async fn handlers_reject_mismatched_sharding_consistently() {
        let app = test_app_state("handler_sharding_errors", 5);
        let owner = Principal::from_slice(&[13]);
        let space_id = "handler_sharding_space".to_string();
        let wrong = || HeaderVals(String::new(), 99);

        let create_input = CreateOrUpdateSpaceInput {
            user: owner,
            space_id: space_id.clone(),
            tier: 1,
        };
        let token_input = AddSpaceTokenInput {
            scope: TokenScope::Read,
            name: "reader".to_string(),
            expires_at: None,
            labels: None,
        };
        let update_input = UpdateSpaceInput {
            name: Some("ignored".to_string()),
            ..Default::default()
        };

        let info = err_json(
            get_info(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(
            info["error"]["message"]
                .as_str()
                .unwrap()
                .contains("sharding")
        );

        let _ = err_json(
            get_formation_status(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            post_formation(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
                AppBytes(Bytes::new()),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            post_recall(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
                AppBytes(Bytes::new()),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            post_maintenance(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
                AppBytes(Bytes::new()),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            execute_kip_readonly(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
                AppBytes(Bytes::new()),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            get_or_init_user(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
                AppBytes(Bytes::new()),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            get_conversation(
                State(app.clone()),
                AppPath((space_id.clone(), "1".to_string())),
                AppQuery(ConversationDeltaQuery {
                    messages_offset: None,
                    artifacts_offset: None,
                    collection: None,
                }),
                accept_json(),
                wrong(),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            get_conversation_delta(
                State(app.clone()),
                AppPath((space_id.clone(), "1".to_string())),
                AppQuery(ConversationDeltaQuery {
                    messages_offset: None,
                    artifacts_offset: None,
                    collection: None,
                }),
                accept_json(),
                wrong(),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            list_conversations(
                State(app.clone()),
                AppPath(space_id.clone()),
                AppQuery(Pagination {
                    cursor: None,
                    limit: None,
                    collection: None,
                }),
                accept_json(),
                wrong(),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;

        let _ = err_json(
            list_space_tokens(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            add_space_token(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
                json_bytes(&token_input),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            revoke_space_token(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
                json_bytes(&RevokeSpaceTokenInput {
                    token: "STunused".to_string(),
                    name: None,
                }),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            update_space(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
                json_bytes(&update_input),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            restart_formation(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
                json_bytes(&FormationRestartInput { conversation: 1 }),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            get_byok(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            update_byok(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                wrong(),
                AppBytes(Bytes::new()),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            create_space(
                State(app.clone()),
                accept_json(),
                wrong(),
                json_bytes(&create_input),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        let _ = err_json(
            update_space_tier(
                State(app),
                AppPath(space_id),
                accept_json(),
                wrong(),
                json_bytes(&create_input),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }

    #[tokio::test]
    async fn update_space_tier_reports_unknown_space_as_not_found() {
        let app = test_app_state("handler_tier_missing", 0);

        let _ = err_json(
            update_space_tier(
                State(app.clone()),
                AppPath("handler_tier_missing_space".to_string()),
                accept_json(),
                headers(&app),
                json_bytes(&CreateOrUpdateSpaceInput {
                    user: Principal::from_slice(&[11]),
                    space_id: "handler_tier_missing_space".to_string(),
                    tier: 2,
                }),
            )
            .await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }

    #[tokio::test]
    async fn conversation_handlers_read_collections_and_deltas() {
        let app = test_app_state("handler_conversations", 0);
        let space_id = "handler_conversations_space";
        let space = create_loaded_space(&app, space_id).await;
        let now = unix_ms();

        let formation_id = space
            .memory
            .add_conversation(ConversationRef::from(&Conversation {
                user: SELF_USER_ID,
                status: ConversationStatus::Completed,
                label: Some("formation".to_string()),
                messages: vec![json!({"role": "user", "content": "hello"})],
                created_at: now,
                updated_at: now,
                ..Default::default()
            }))
            .await
            .unwrap();
        let recall_id = space
            .recall
            .conversations
            .add_conversation(ConversationRef::from(&Conversation {
                user: SELF_USER_ID,
                status: ConversationStatus::Completed,
                label: Some("recall".to_string()),
                created_at: now + 1,
                updated_at: now + 1,
                ..Default::default()
            }))
            .await
            .unwrap();
        let formation = ok_json(
            get_conversation(
                State(app.clone()),
                AppPath((space_id.to_string(), formation_id.to_string())),
                AppQuery(ConversationDeltaQuery {
                    messages_offset: None,
                    artifacts_offset: None,
                    collection: None,
                }),
                accept_json(),
                headers(&app),
            )
            .await,
        )
        .await;
        assert_eq!(formation["result"]["label"], "formation");

        let delta = ok_json(
            get_conversation_delta(
                State(app.clone()),
                AppPath((space_id.to_string(), formation_id.to_string())),
                AppQuery(ConversationDeltaQuery {
                    messages_offset: Some(1),
                    artifacts_offset: Some(0),
                    collection: None,
                }),
                accept_json(),
                headers(&app),
            )
            .await,
        )
        .await;
        assert_eq!(delta["result"]["_id"], formation_id);
        assert_eq!(delta["result"]["messages"].as_array().unwrap().len(), 0);

        let recall = ok_json(
            get_conversation(
                State(app.clone()),
                AppPath((space_id.to_string(), recall_id.to_string())),
                AppQuery(ConversationDeltaQuery {
                    messages_offset: None,
                    artifacts_offset: None,
                    collection: Some("recall".to_string()),
                }),
                accept_json(),
                headers(&app),
            )
            .await,
        )
        .await;
        assert_eq!(recall["result"]["label"], "recall");

        let listed = ok_json(
            list_conversations(
                State(app.clone()),
                AppPath(space_id.to_string()),
                AppQuery(Pagination {
                    cursor: None,
                    limit: Some(1),
                    collection: None,
                }),
                accept_json(),
                headers(&app),
            )
            .await,
        )
        .await;
        assert_eq!(listed["result"].as_array().unwrap().len(), 1);
        assert!(listed["next_cursor"].is_string());

        let invalid_id = err_json(
            get_conversation(
                State(app),
                AppPath((space_id.to_string(), "not-a-number".to_string())),
                AppQuery(ConversationDeltaQuery {
                    messages_offset: None,
                    artifacts_offset: None,
                    collection: None,
                }),
                accept_json(),
                HeaderVals(String::new(), 0),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(
            invalid_id["error"]["message"]
                .as_str()
                .unwrap()
                .contains("invalid conversation_id")
        );
    }

    #[tokio::test]
    async fn runtime_handlers_cover_parse_auth_and_readonly_paths() {
        let app = test_app_state("handler_runtime", 0);
        let space_id = "handler_runtime_space";
        let space = create_loaded_space(&app, space_id).await;
        space
            .update(UpdateSpaceInput {
                public: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();

        let formation_ok = match post_formation(
            State(app.clone()),
            AppPath(space_id.to_string()),
            accept_from_headers(Some("text/markdown"), Some("application/json"), None),
            headers(&app),
            json_bytes(&FormationInput {
                messages: vec![Message {
                    role: "user".to_string(),
                    content: vec!["remember handler success".to_string().into()],
                    ..Default::default()
                }],
                context: Some(InputContext {
                    counterparty: Some("handler-user".to_string()),
                    agent: Some("handler-agent".to_string()),
                    source: Some("handler-source".to_string()),
                    topic: Some("handler-topic".to_string()),
                }),
                timestamp: None,
            }),
        )
        .await
        {
            Ok(response) => response.into_response(),
            Err(err) => panic!("unexpected formation error: {}", err.message),
        };
        assert_eq!(formation_ok.status(), StatusCode::OK);
        wait_until_idle(&space).await;

        let recall_ok = ok_json(
            post_recall(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                headers(&app),
                json_bytes(&RecallInput {
                    budget: None,
                    query: "What did the handler remember?".to_string(),
                    context: Some(InputContext {
                        counterparty: Some("handler-user".to_string()),
                        agent: None,
                        source: None,
                        topic: Some("handler-topic".to_string()),
                    }),
                }),
            )
            .await,
        )
        .await;
        assert!(recall_ok["result"]["conversation"].is_number());
        // Loading the Space for that recall kicks its first scheduled
        // maintenance (it has formed memory and was never maintained), which
        // runs in the background; a manual request meanwhile is refused.
        wait_until_idle(&space).await;

        let maintenance_ok = ok_json(
            post_maintenance(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                headers(&app),
                json_bytes(&MaintenanceInput {
                    scope: MaintenanceScope::Quick,
                    formation_id: 1,
                    ..Default::default()
                }),
            )
            .await,
        )
        .await;
        assert!(maintenance_ok["result"]["conversation"].is_number());

        let formation_err = err_json(
            post_formation(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                headers(&app),
                AppBytes(Bytes::from_static(b"{")),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(
            formation_err["error"]["message"]
                .as_str()
                .unwrap()
                .contains("parse JSON error")
        );

        let recall_err = err_json(
            post_recall(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(String::new(), 1),
                AppBytes(Bytes::from_static(b"{}")),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(
            recall_err["error"]["message"]
                .as_str()
                .unwrap()
                .contains("does not match")
        );

        let maintenance_err = err_json(
            post_maintenance(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_from_headers(Some("application/json"), Some("text/markdown"), None),
                headers(&app),
                AppBytes(Bytes::from_static(b"not json")),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(
            maintenance_err["error"]["message"]
                .as_str()
                .unwrap()
                .contains("invalid input")
        );

        let kip = ok_json(
            execute_kip_readonly(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                headers(&app),
                AppBytes(Bytes::from_static(br#"{"command":"DESCRIBE PRIMER"}"#)),
            )
            .await,
        )
        .await;
        assert!(kip.as_object().is_some_and(|obj| !obj.is_empty()));

        let user = ok_json(
            get_or_init_user(
                State(app),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(String::new(), 0),
                json_bytes(&GetOrInitUserInput {
                    user: "external-user-1".to_string(),
                    name: Some("External User".to_string()),
                }),
            )
            .await,
        )
        .await;
        assert_eq!(user["result"]["schema_ref"], profile!("Person"));
        assert_eq!(user["result"]["key"], "external-user-1");
    }

    #[tokio::test]
    // Each handler future is awaited on the heap: this test drives fifteen of
    // them in one frame, and a KIP 2.0 envelope is a larger value than the 1.x
    // one it replaced — enough to push the frame past a test thread's stack.
    async fn memory_evolution_endpoints_enforce_auth_matrix() {
        let signing_key = signing_key(7);
        let app = test_app_state_with_signing_key("mem_auth", 0, &signing_key);
        let space_id = "mem_auth_space";
        let space = create_loaded_space(&app, space_id).await;

        let probe_body = || json_bytes(&json!({"query": "anything"}));
        let recall_body = || json_bytes(&json!({"query": "anything"}));
        let pin_body = || json_bytes(&json!({"entity": "C-999", "pinned": true}));
        let forget_body = || json_bytes(&json!({"entities": ["C-999"], "dry_run": true}));
        let shadow_body = || json_bytes(&json!({"policy": crate::types::MemoryPolicy::default()}));
        let no_token = || HeaderVals(String::new(), 0);

        // Private space, no token: every evolution endpoint rejects.
        err_json(
            Box::pin(post_probe(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
                probe_body(),
            ))
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;
        err_json(
            Box::pin(post_recall_structured(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
                recall_body(),
            ))
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;
        err_json(
            Box::pin(get_memory_status(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
            ))
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;
        err_json(
            Box::pin(post_memory_pin(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
                pin_body(),
            ))
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;
        err_json(
            Box::pin(post_memory_forget(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
                forget_body(),
            ))
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;
        err_json(
            Box::pin(post_shadow_eval(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
                shadow_body(),
            ))
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;

        // Public space: read endpoints open up; write/management must not.
        space
            .update(UpdateSpaceInput {
                public: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        ok_json(
            Box::pin(post_probe(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
                probe_body(),
            ))
            .await,
        )
        .await;
        ok_json(
            Box::pin(get_memory_status(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
            ))
            .await,
        )
        .await;
        ok_json(
            Box::pin(post_recall_structured(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
                recall_body(),
            ))
            .await,
        )
        .await;
        err_json(
            Box::pin(post_memory_pin(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
                pin_body(),
            ))
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;
        err_json(
            Box::pin(post_memory_forget(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
                forget_body(),
            ))
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;
        err_json(
            Box::pin(post_shadow_eval(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                no_token(),
                shadow_body(),
            ))
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;

        // Write-scoped CWT: pin/forget pass the gate; shadow_eval passes
        // auth and fails only on the empty replay corpus — proving the
        // barrier really was authentication.
        let write_cwt = signed_token(&signing_key, SELF_USER_ID, space_id, "write");
        let with_token = || HeaderVals(write_cwt.clone(), 0);
        // The nonexistent entity draws a KIP domain error — not 401: the
        // request got through the gate and reached the graph.
        let pin_err = err_json(
            Box::pin(post_memory_pin(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                with_token(),
                pin_body(),
            ))
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(
            pin_err["error"]["message"]
                .as_str()
                .unwrap()
                .contains("pin failed"),
            "{pin_err}"
        );
        let forget_ok = ok_json(
            Box::pin(post_memory_forget(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                with_token(),
                forget_body(),
            ))
            .await,
        )
        .await;
        assert_eq!(forget_ok["result"]["dry_run"], true);
        // The recall_structured call above left a completed recall to
        // replay, so an authorized shadow evaluation runs end to end.
        let shadow_ok = ok_json(
            Box::pin(post_shadow_eval(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                with_token(),
                shadow_body(),
            ))
            .await,
        )
        .await;
        assert!(
            shadow_ok["result"]["compared_at"].is_number(),
            "{shadow_ok}"
        );
    }

    #[tokio::test]
    async fn conversation_handlers_reject_label_restricted_tokens() {
        let app = test_app_state_with_auth_enabled("handler_conv_labels", 0);
        let space_id = "handler_conv_labels_space";
        let space = create_loaded_space(&app, space_id).await;
        let now = unix_ms();

        let labeled_token = "SThandler-labeled".to_string();
        space
            .add_space_token(
                labeled_token.clone(),
                AddSpaceTokenInput {
                    scope: TokenScope::Read,
                    name: "hr-viewer".to_string(),
                    expires_at: None,
                    labels: Some(vec!["hr".to_string()]),
                },
                now,
            )
            .await
            .unwrap();
        let plain_token = "SThandler-plain".to_string();
        space
            .add_space_token(
                plain_token.clone(),
                AddSpaceTokenInput {
                    scope: TokenScope::Read,
                    name: "plain-reader".to_string(),
                    expires_at: None,
                    labels: None,
                },
                now,
            )
            .await
            .unwrap();
        let conv_id = space
            .recall
            .conversations
            .add_conversation(ConversationRef::from(&Conversation {
                user: SELF_USER_ID,
                status: ConversationStatus::Completed,
                label: Some("recall".to_string()),
                created_at: now,
                updated_at: now,
                ..Default::default()
            }))
            .await
            .unwrap();

        // Recall conversations persist the unrestricted runner history; a
        // label-restricted token must not read them through any endpoint.
        let recall_query = || ConversationDeltaQuery {
            messages_offset: None,
            artifacts_offset: None,
            collection: Some("recall".to_string()),
        };
        let _ = err_json(
            get_conversation(
                State(app.clone()),
                AppPath((space_id.to_string(), conv_id.to_string())),
                AppQuery(recall_query()),
                accept_json(),
                HeaderVals(labeled_token.clone(), 0),
            )
            .await,
            StatusCode::FORBIDDEN,
        )
        .await;
        let _ = err_json(
            get_conversation_delta(
                State(app.clone()),
                AppPath((space_id.to_string(), conv_id.to_string())),
                AppQuery(recall_query()),
                accept_json(),
                HeaderVals(labeled_token.clone(), 0),
            )
            .await,
            StatusCode::FORBIDDEN,
        )
        .await;
        let _ = err_json(
            list_conversations(
                State(app.clone()),
                AppPath(space_id.to_string()),
                AppQuery(Pagination {
                    cursor: None,
                    limit: None,
                    collection: Some("recall".to_string()),
                }),
                accept_json(),
                HeaderVals(labeled_token, 0),
            )
            .await,
            StatusCode::FORBIDDEN,
        )
        .await;

        // An unrestricted token still reads them.
        let read = ok_json(
            get_conversation(
                State(app.clone()),
                AppPath((space_id.to_string(), conv_id.to_string())),
                AppQuery(recall_query()),
                accept_json(),
                HeaderVals(plain_token.clone(), 0),
            )
            .await,
        )
        .await;
        assert_eq!(read["result"]["label"], "recall");

        // Unknown collection names error instead of falling through to the
        // formation collection.
        let _ = err_json(
            get_conversation(
                State(app.clone()),
                AppPath((space_id.to_string(), conv_id.to_string())),
                AppQuery(ConversationDeltaQuery {
                    messages_offset: None,
                    artifacts_offset: None,
                    collection: Some("Recall".to_string()),
                }),
                accept_json(),
                HeaderVals(plain_token.clone(), 0),
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;

        // Anonymous readers on a public space must not reach recall
        // conversations: runs from the private era may embed labeled wiki
        // tool output verbatim, and flipping `public` cannot be allowed to
        // hand that history to the world.
        space
            .update(UpdateSpaceInput {
                public: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        let _ = err_json(
            get_conversation(
                State(app.clone()),
                AppPath((space_id.to_string(), conv_id.to_string())),
                AppQuery(recall_query()),
                accept_json(),
                HeaderVals(String::new(), 0),
            )
            .await,
            StatusCode::FORBIDDEN,
        )
        .await;
        let _ = err_json(
            list_conversations(
                State(app.clone()),
                AppPath(space_id.to_string()),
                AppQuery(Pagination {
                    cursor: None,
                    limit: None,
                    collection: Some("recall".to_string()),
                }),
                accept_json(),
                HeaderVals(String::new(), 0),
            )
            .await,
            StatusCode::FORBIDDEN,
        )
        .await;
        // …while the default formation collection stays anonymously
        // listable on public spaces, and real credentials keep reading
        // recall conversations.
        let _ = ok_json(
            list_conversations(
                State(app.clone()),
                AppPath(space_id.to_string()),
                AppQuery(Pagination {
                    cursor: None,
                    limit: None,
                    collection: None,
                }),
                accept_json(),
                HeaderVals(String::new(), 0),
            )
            .await,
        )
        .await;
        let read = ok_json(
            get_conversation(
                State(app.clone()),
                AppPath((space_id.to_string(), conv_id.to_string())),
                AppQuery(recall_query()),
                accept_json(),
                HeaderVals(plain_token, 0),
            )
            .await,
        )
        .await;
        assert_eq!(read["result"]["label"], "recall");
    }

    #[tokio::test]
    async fn runtime_handlers_accept_space_tokens_when_cw_auth_is_enabled() {
        let app = test_app_state_with_auth_enabled("handler_space_token_auth", 0);
        let space_id = "handler_space_token_auth_space";
        let space = create_loaded_space(&app, space_id).await;
        let read_token = "SThandler-read".to_string();
        let write_token = "SThandler-write".to_string();
        space
            .add_space_token(
                read_token.clone(),
                AddSpaceTokenInput {
                    scope: TokenScope::Read,
                    name: "reader".to_string(),
                    expires_at: None,
                    labels: None,
                },
                unix_ms(),
            )
            .await
            .unwrap();
        space
            .add_space_token(
                write_token.clone(),
                AddSpaceTokenInput {
                    scope: TokenScope::Write,
                    name: "writer".to_string(),
                    expires_at: None,
                    labels: None,
                },
                unix_ms(),
            )
            .await
            .unwrap();

        let unauthorized = err_json(
            get_info(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(String::new(), 0),
            )
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;
        assert_eq!(
            unauthorized["error"]["message"].as_str(),
            Some("authentication failed")
        );

        let info = ok_json(
            get_info(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(read_token.clone(), 0),
            )
            .await,
        )
        .await;
        assert_eq!(info["result"]["id"], space_id);

        let status = ok_json(
            get_formation_status(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(read_token.clone(), 0),
            )
            .await,
        )
        .await;
        assert_eq!(status["result"]["id"], space_id);

        let recall = ok_json(
            post_recall(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(read_token.clone(), 0),
                json_bytes(&RecallInput {
                    budget: None,
                    query: "Space token recall?".to_string(),
                    context: None,
                }),
            )
            .await,
        )
        .await;
        assert!(recall["result"]["conversation"].is_number());

        let kip = ok_json(
            execute_kip_readonly(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(read_token.clone(), 0),
                AppBytes(Bytes::from_static(br#"{"command":"DESCRIBE PRIMER"}"#)),
            )
            .await,
        )
        .await;
        assert!(kip.as_object().is_some_and(|obj| !obj.is_empty()));

        let user = ok_json(
            get_or_init_user(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(write_token.clone(), 0),
                json_bytes(&GetOrInitUserInput {
                    user: "space-token-user".to_string(),
                    name: None,
                }),
            )
            .await,
        )
        .await;
        assert!(user["result"].to_string().contains("space-token-user"));

        let formation = match post_formation(
            State(app.clone()),
            AppPath(space_id.to_string()),
            accept_json(),
            HeaderVals(write_token.clone(), 0),
            json_bytes(&FormationInput {
                messages: vec![Message {
                    role: "user".to_string(),
                    content: vec!["remember via space token".to_string().into()],
                    ..Default::default()
                }],
                context: None,
                timestamp: None,
            }),
        )
        .await
        {
            Ok(value) => response_json(value.into_response()).await,
            Err(err) => panic!("unexpected formation error: {}", err.message),
        };
        let formation_id = formation["result"]["conversation"].as_u64().unwrap();
        for _ in 0..100 {
            if !space.is_processing() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!space.is_processing());

        let conversation = ok_json(
            get_conversation(
                State(app.clone()),
                AppPath((space_id.to_string(), formation_id.to_string())),
                AppQuery(ConversationDeltaQuery {
                    messages_offset: None,
                    artifacts_offset: None,
                    collection: None,
                }),
                accept_json(),
                HeaderVals(read_token.clone(), 0),
            )
            .await,
        )
        .await;
        assert_eq!(conversation["result"]["_id"], formation_id);

        let delta = ok_json(
            get_conversation_delta(
                State(app.clone()),
                AppPath((space_id.to_string(), formation_id.to_string())),
                AppQuery(ConversationDeltaQuery {
                    messages_offset: Some(0),
                    artifacts_offset: Some(0),
                    collection: None,
                }),
                accept_json(),
                HeaderVals(read_token.clone(), 0),
            )
            .await,
        )
        .await;
        assert_eq!(delta["result"]["_id"], formation_id);

        let list = ok_json(
            list_conversations(
                State(app.clone()),
                AppPath(space_id.to_string()),
                AppQuery(Pagination {
                    cursor: None,
                    limit: Some(5),
                    collection: None,
                }),
                accept_json(),
                HeaderVals(read_token, 0),
            )
            .await,
        )
        .await;
        assert!(
            list["result"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        );

        let maintenance = ok_json(
            post_maintenance(
                State(app),
                AppPath(space_id.to_string()),
                accept_json(),
                HeaderVals(write_token, 0),
                json_bytes(&MaintenanceInput {
                    scope: MaintenanceScope::Quick,
                    ..Default::default()
                }),
            )
            .await,
        )
        .await;
        assert!(maintenance["result"]["conversation"].is_number());
    }

    #[cfg(feature = "wiki")]
    #[tokio::test]
    async fn wiki_handlers_commit_search_read_and_conflict_mapping() {
        let app = test_app_state("handler_wiki", 0);
        let space_id = "handler_wiki_space".to_string();
        create_loaded_space(&app, &space_id).await;

        // Commit via JSON body.
        let commit = ok_json(
            post_wiki_commit(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&crate::wiki::WikiCommitInput {
                    title: "回滚手册".to_string(),
                    content: "# 回滚手册\n\n生产事故时按引用校验和回滚到上一版本。\n".to_string(),
                    ..Default::default()
                }),
            )
            .await,
        )
        .await;
        let doc_id = commit["result"]["doc"]["id"].as_u64().unwrap();
        let version_id = commit["result"]["version"]["id"].as_u64().unwrap();
        assert!(commit["result"]["created"].as_bool().unwrap());

        // Search returns hits with citations.
        let search = ok_json(
            post_wiki_search(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&crate::wiki::WikiSearchInput::from_query(
                    "回滚".to_string(),
                )),
            )
            .await,
        )
        .await;
        let uri = search["result"]["hits"][0]["citation"]["uri"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(uri.starts_with(&format!("wiki://{space_id}/{doc_id}@{version_id}#")));

        // Doc detail with TOC, and full content read.
        let detail = ok_json(
            get_wiki_doc(
                State(app.clone()),
                AppPath((space_id.clone(), doc_id)),
                accept_json(),
                headers(&app),
            )
            .await,
        )
        .await;
        assert!(
            detail["result"]["toc"]
                .as_array()
                .is_some_and(|t| !t.is_empty())
        );
        let content = ok_json(
            get_wiki_content(
                State(app.clone()),
                AppPath((space_id.clone(), doc_id)),
                AppQuery(WikiContentQuery::default()),
                accept_json(),
                headers(&app),
            )
            .await,
        )
        .await;
        assert!(
            content["result"]["content"]
                .as_str()
                .unwrap()
                .contains("回滚")
        );

        // Verify the citation URI over HTTP.
        let verify = ok_json(
            post_wiki_verify(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&crate::wiki::WikiVerifyInput {
                    uri: Some(
                        uri.replace(&format!("wiki://{space_id}"), "wiki://handler_wiki_space"),
                    ),
                    ..Default::default()
                }),
            )
            .await,
        )
        .await;
        assert_eq!(verify["result"]["status"].as_str(), Some("valid"));

        // Stale CAS maps to 409 with structured current_version data.
        let conflict = err_json(
            post_wiki_commit(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&crate::wiki::WikiCommitInput {
                    doc_id: Some(doc_id),
                    parent_version: Some(version_id + 999),
                    title: "回滚手册".to_string(),
                    content: "# 回滚手册\n\n不同内容。\n".to_string(),
                    ..Default::default()
                }),
            )
            .await,
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(
            conflict["error"]["data"]["current_version"].as_u64(),
            Some(version_id)
        );

        // Unknown doc maps to 404.
        let _ = err_json(
            get_wiki_doc(
                State(app.clone()),
                AppPath((space_id.clone(), 999_999)),
                accept_json(),
                headers(&app),
            )
            .await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }

    /// M4 acceptance over HTTP: a space token restricted to other labels
    /// cannot retrieve a labeled probe document; a token granted the label
    /// can. The filter runs inside the retrieval query itself.
    #[cfg(feature = "wiki")]
    #[tokio::test]
    async fn wiki_restricted_token_cannot_see_labeled_probe() {
        let app = test_app_state_with_auth_enabled("handler_wiki_acl", 0);
        let space_id = "handler_wiki_acl_space".to_string();
        let space = create_loaded_space(&app, &space_id).await;

        // Seed one open and one labeled probe document directly.
        space
            .wiki
            .commit(
                "admin".to_string(),
                crate::wiki::WikiCommitInput {
                    title: "公开文档".to_string(),
                    content: "# 公开文档\n\n公开探针：晨雾灯塔。\n".to_string(),
                    ..Default::default()
                },
                unix_ms(),
            )
            .await
            .unwrap();
        space
            .wiki
            .commit(
                "admin".to_string(),
                crate::wiki::WikiCommitInput {
                    title: "机密文档".to_string(),
                    content: "# 机密文档\n\n机密探针：夜航坐标。\n".to_string(),
                    acl_label: Some("secret".to_string()),
                    ..Default::default()
                },
                unix_ms(),
            )
            .await
            .unwrap();

        // Two space tokens: one restricted to an unrelated label, one
        // granted "secret".
        space
            .add_space_token(
                "STouter".to_string(),
                AddSpaceTokenInput {
                    scope: TokenScope::Read,
                    name: "outsider".to_string(),
                    expires_at: None,
                    labels: Some(vec!["public-team".to_string()]),
                },
                unix_ms(),
            )
            .await
            .unwrap();
        space
            .add_space_token(
                "STinner".to_string(),
                AddSpaceTokenInput {
                    scope: TokenScope::Read,
                    name: "insider".to_string(),
                    expires_at: None,
                    labels: Some(vec!["secret".to_string()]),
                },
                unix_ms(),
            )
            .await
            .unwrap();

        let search = |token: &str, query: &str| {
            let app = app.clone();
            let space_id = space_id.clone();
            let token = token.to_string();
            let query = query.to_string();
            async move {
                ok_json(
                    post_wiki_search(
                        State(app),
                        AppPath(space_id),
                        accept_json(),
                        HeaderVals(token, 0),
                        json_bytes(&crate::wiki::WikiSearchInput::from_query(query)),
                    )
                    .await,
                )
                .await
            }
        };

        // Restricted token: the labeled probe is invisible at the database
        // level, unlabeled content still searchable.
        let miss = search("STouter", "夜航坐标").await;
        assert_eq!(miss["result"]["hits"].as_array().unwrap().len(), 0);
        assert_eq!(miss["result"]["total_docs_matched"].as_u64(), Some(0));
        let open_hit = search("STouter", "晨雾灯塔").await;
        assert_eq!(open_hit["result"]["hits"].as_array().unwrap().len(), 1);

        // Granted token sees the probe.
        let hit = search("STinner", "夜航坐标").await;
        assert_eq!(hit["result"]["hits"].as_array().unwrap().len(), 1);

        // Restricted tokens cannot read the audit log.
        let _ = err_json(
            list_wiki_events(
                State(app.clone()),
                AppPath(space_id.clone()),
                AppQuery(WikiEventsQuery::default()),
                accept_json(),
                HeaderVals("STouter".to_string(), 0),
            )
            .await,
            StatusCode::FORBIDDEN,
        )
        .await;
    }

    #[cfg(feature = "wiki")]
    #[tokio::test]
    async fn wiki_import_export_round_trip_over_http() {
        let app = test_app_state("handler_wiki_okf", 0);
        let space_id = "handler_wiki_okf_space".to_string();
        create_loaded_space(&app, &space_id).await;

        let import = ok_json(
            post_wiki_import(
                State(app.clone()),
                AppPath(space_id.clone()),
                accept_json(),
                headers(&app),
                json_bytes(&crate::wiki::WikiImportInput {
                    entries: vec![crate::wiki::WikiBundleEntry {
                        path: "guides/setup.md".to_string(),
                        content: "---\ntype: Guide\ncustom_key: 保留\n---\n\n# 安装指南\n\n执行安装脚本。\n"
                            .to_string(),
                    }],
                    namespace: Some("kb".to_string()),
                }),
            )
            .await,
        )
        .await;
        assert_eq!(import["result"]["created"].as_u64(), Some(1));

        let export = ok_json(
            get_wiki_export(
                State(app.clone()),
                AppPath(space_id.clone()),
                AppQuery(WikiExportQuery {
                    namespace: Some("kb".to_string()),
                }),
                accept_json(),
                headers(&app),
            )
            .await,
        )
        .await;
        assert_eq!(export["result"]["docs"].as_u64(), Some(1));
        let entries = export["result"]["entries"].as_array().unwrap();
        let paths: Vec<&str> = entries
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"guides/setup.md"));
        assert!(paths.contains(&"index.md"));
        assert!(paths.contains(&"manifest.json"));
        let doc_entry = entries
            .iter()
            .find(|e| e["path"] == "guides/setup.md")
            .unwrap();
        let content = doc_entry["content"].as_str().unwrap();
        assert!(content.contains("custom_key: 保留"));
        assert!(content.contains("x_anda_doc_id:"));
    }

    #[tokio::test]
    async fn busy_maintenance_restart_and_forget_return_conflict() {
        use anda_core::{AgentOutput, BoxError, BoxPinFut, CompletionRequest};
        use anda_engine::model::CompletionFeaturesDyn;
        use std::sync::Arc;
        use tokio::sync::Notify;

        #[derive(Debug)]
        struct BlockingCompleter {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        impl CompletionFeaturesDyn for BlockingCompleter {
            fn model_name(&self) -> String {
                "blocking-handler-model".to_string()
            }

            fn completion(
                &self,
                _req: CompletionRequest,
            ) -> BoxPinFut<Result<AgentOutput, BoxError>> {
                let entered = self.entered.clone();
                let release = self.release.clone();
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(AgentOutput {
                        content: "done".to_string(),
                        ..Default::default()
                    })
                })
            }
        }

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let app = app_state_core(
            "handler_busy_conflict",
            models_with_completer(BlockingCompleter {
                entered: entered.clone(),
                release: release.clone(),
            }),
            vec![],
            "test-version",
            0,
        );
        let space_id = "handler_busy_conflict_space";
        let space = create_loaded_space(&app, space_id).await;

        let started = entered.notified();
        let _ = ok_json(
            post_maintenance(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                headers(&app),
                json_bytes(&MaintenanceInput {
                    scope: MaintenanceScope::Quick,
                    ..Default::default()
                }),
            )
            .await,
        )
        .await;
        started.await;

        let maintenance_busy = err_json(
            post_maintenance(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                headers(&app),
                json_bytes(&MaintenanceInput::default()),
            )
            .await,
            StatusCode::CONFLICT,
        )
        .await;
        assert!(
            maintenance_busy["error"]["message"]
                .as_str()
                .unwrap()
                .contains("cannot start maintenance")
        );

        err_json(
            restart_formation(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                headers(&app),
                json_bytes(&FormationRestartInput { conversation: 1 }),
            )
            .await,
            StatusCode::CONFLICT,
        )
        .await;
        let forget_busy = err_json(
            post_memory_forget(
                State(app.clone()),
                AppPath(space_id.to_string()),
                accept_json(),
                headers(&app),
                json_bytes(&crate::types::MemoryForgetInput {
                    entities: vec!["C-1".to_string()],
                    dry_run: false,
                }),
            )
            .await,
            StatusCode::CONFLICT,
        )
        .await;
        assert!(
            forget_busy["error"]["message"]
                .as_str()
                .unwrap()
                .contains("maintenance cycle is running")
        );

        release.notify_one();
        wait_until_idle(&space).await;
        space.close().await.unwrap();
    }
}
