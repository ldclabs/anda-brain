use super::*;
use crate::runtime_api::{AttentionQuery, AttentionResponse, RuntimeError, RuntimeStatus};

pub(crate) fn runtime_error(error: RuntimeError) -> AppError {
    use http::StatusCode;
    let status = match &error {
        RuntimeError::Invalid(_) => StatusCode::BAD_REQUEST,
        RuntimeError::Unauthorized => StatusCode::UNAUTHORIZED,
        RuntimeError::Forbidden => StatusCode::FORBIDDEN,
        RuntimeError::NotFound => StatusCode::NOT_FOUND,
        RuntimeError::Conflict(_) => StatusCode::CONFLICT,
        RuntimeError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        RuntimeError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    AppError::with_status(status, error.to_string())
}

/// The Space's runtime and the native subject the credential maps to.
async fn bound_runtime(
    app: &AppState,
    space_id: &str,
    token: &str,
    sharding: u32,
    scope: TokenScope,
    require_observer: bool,
) -> Result<
    (
        Arc<crate::runtime_api::MemoryRuntime>,
        crate::runtime_api::RuntimeCaller,
    ),
    RuntimeError,
> {
    let (space, credential) =
        crate::authz::runtime_credentials(app, space_id, token, Some(sharding), scope).await?;
    let runtime = space.memory_runtime().ok_or_else(|| {
        let unbound = if require_observer {
            "observer bindings are not installed"
        } else {
            "runtime bindings are not installed"
        };
        RuntimeError::Unavailable(unbound.into())
    })?;
    let caller = runtime.map_credential(&credential)?;
    if require_observer && !caller.observer {
        return Err(RuntimeError::Forbidden);
    }
    space.resume_background_work();
    Ok((runtime, caller))
}

pub async fn get_attention(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppQuery(input): AppQuery<AttentionQuery>,
) -> Result<impl IntoResponse, AppError> {
    let (runtime, caller) =
        bound_runtime(&app, &space_id, &token, sharding, TokenScope::Read, false)
            .await
            .map_err(runtime_error)?;
    let page = runtime.inbox(&caller, input).await.map_err(runtime_error)?;
    Ok(ct.response(RpcResponse::success(page)))
}

pub async fn post_attention_response(
    State(app): State<AppState>,
    AppPath((space_id, id)): AppPath<(String, String)>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    let (runtime, caller) =
        bound_runtime(&app, &space_id, &token, sharding, TokenScope::Write, false)
            .await
            .map_err(runtime_error)?;
    let input: AttentionResponse =
        parse_object(&ct, &body, "structured JSON/CBOR response required")?;
    let result = runtime
        .respond(caller, id, input)
        .await
        .map_err(runtime_error)?;
    Ok(ct.response(RpcResponse::success(result)))
}

pub async fn post_outcome(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
    AppBytes(body): AppBytes,
) -> Result<impl IntoResponse, AppError> {
    let (runtime, caller) =
        bound_runtime(&app, &space_id, &token, sharding, TokenScope::Write, true)
            .await
            .map_err(runtime_error)?;
    let input: crate::consequence::OutcomeInput =
        parse_object(&ct, &body, "structured JSON/CBOR observation required")?;
    let receipt = runtime
        .submit_outcome(caller, input)
        .await
        .map_err(runtime_error)?;
    Ok(ct.response(RpcResponse::success(receipt)))
}

pub async fn get_runtime_status(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    HeaderVals(token, sharding): HeaderVals,
) -> Result<impl IntoResponse, AppError> {
    let (space, credential) = crate::authz::runtime_credentials(
        &app,
        &space_id,
        &token,
        Some(sharding),
        TokenScope::Read,
    )
    .await
    .map_err(runtime_error)?;
    let status = if let Some(runtime) = space.memory_runtime() {
        let caller = runtime.map_credential(&credential).map_err(runtime_error)?;
        runtime
            .status(&caller, app.runtime_cwt_verifier_enabled())
            .await
            .map_err(runtime_error)?
    } else {
        RuntimeStatus::unconfigured()
    };
    space.resume_background_work();
    Ok(ct.response(RpcResponse::success(status)))
}
