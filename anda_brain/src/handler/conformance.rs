//! Loopback-only conformance harness admin endpoints.
//!
//! Mounted ONLY when `anda_brain` is started with `--conformance-harness`
//! (`ANDA_BRAIN_CONFORMANCE_HARNESS=true`) bound to a loopback address.
//! Every endpoint drives the real `anda_cognitive_nexus` engine and real
//! `Space` Memory Interface methods; nothing imports or simulates a reference
//! oracle.
use super::*;
use crate::memory_interface::IncomingRequest;
use anda_cognitive_nexus::{
    governance::{
        AuthContext,
        rows::{AuthorityConditions, AuthorityConstraints, AuthorityScope},
        store::{GrantDraft, PrincipalDraft},
    },
    nexus::DEFAULT_SPACE,
    schema::{SchemaPackage, contracts},
};
use serde::Deserialize;
use serde_json::Value as Json;
use std::collections::BTreeSet;

#[derive(Deserialize)]
struct ConformanceKipInput {
    #[serde(default)]
    request: Option<Json>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    parameters: Option<serde_json::Map<String, Json>>,
    #[serde(default)]
    principal: Option<String>,
    #[serde(default)]
    ensure_principal: Option<PrincipalInput>,
    #[serde(default)]
    create_grant: Option<GrantInput>,
    #[serde(default)]
    revoke_grant: Option<u64>,
    #[serde(default)]
    classify: Option<ClassifyInput>,
    #[serde(default)]
    repair_recording: Option<anda_kip::cognitive::RecordingRepair>,
}

#[derive(Deserialize)]
struct PrincipalInput {
    principal_id: String,
    #[serde(default = "default_principal_class")]
    principal_class: String,
    #[serde(default)]
    display_name: String,
}

fn default_principal_class() -> String {
    "service_identity".into()
}

#[derive(Deserialize)]
struct GrantInput {
    grantee_principal: String,
    actions: Vec<String>,
    #[serde(default)]
    kinds: Vec<String>,
    #[serde(default)]
    schema_refs: Vec<String>,
    #[serde(default)]
    classifications: Vec<String>,
    #[serde(default)]
    elements: Vec<String>,
    #[serde(default)]
    max_results: Option<u64>,
}

#[derive(Deserialize)]
struct ClassifyInput {
    element_id: String,
    classification: String,
}

/// POST /admin/{space_id}/conformance/kip
pub async fn post_conformance_kip(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    AppBytes(body): AppBytes,
) -> Result<Response, AppError> {
    let input: ConformanceKipInput = parse_object(&ct, &body, "expected JSON object")?;
    let space = load_space(&app, &space_id).await?;
    let nexus = space.memory.nexus();
    let sys = nexus.system_session();

    if let Some(p) = input.ensure_principal {
        nexus
            .governance()
            .ensure_principal(PrincipalDraft {
                principal_id: p.principal_id.clone(),
                principal_class: p.principal_class,
                display_name: if p.display_name.is_empty() {
                    p.principal_id
                } else {
                    p.display_name
                },
                auth_provider: "conformance".into(),
                auth_subject: "conformance".into(),
            })
            .await
            .map_err(|e| AppError::bad_request(e.to_string()))?;
    }

    let mut grant_id = None;
    if let Some(g) = input.create_grant {
        let row = sys
            .create_grant(
                DEFAULT_SPACE,
                GrantDraft {
                    space_id: DEFAULT_SPACE.into(),
                    grantee_principal: g.grantee_principal,
                    grantee_group: String::new(),
                    actions: g.actions,
                    scope: AuthorityScope {
                        kinds: g.kinds,
                        schema_refs: g.schema_refs,
                        classifications: g.classifications,
                        elements: g.elements,
                    },
                    conditions: AuthorityConditions::default(),
                    constraints: AuthorityConstraints {
                        max_results: g.max_results,
                        ..Default::default()
                    },
                    delegation_allowed: false,
                },
            )
            .await
            .map_err(|e| AppError::bad_request(e.to_string()))?;
        grant_id = Some(row._id);
    }

    if let Some(id) = input.revoke_grant {
        sys.revoke_grant(DEFAULT_SPACE, id)
            .await
            .map_err(|e| AppError::bad_request(e.to_string()))?;
    }

    if let Some(c) = input.classify {
        let id = c
            .element_id
            .parse()
            .map_err(|e: anda_kip::KipError| AppError::bad_request(e.to_string()))?;
        sys.classify(DEFAULT_SPACE, id, &c.classification)
            .await
            .map_err(|e| AppError::bad_request(e.to_string()))?;
    }

    let session = match input.principal {
        Some(ref principal_id) => nexus.session(AuthContext::principal(principal_id.clone())),
        None => nexus.system_session(),
    };

    if let Some(repair) = input.repair_recording {
        let out = match session.repair_recording(DEFAULT_SPACE, repair).await {
            Ok(result) => json!({ "status": "succeeded", "result": result }),
            Err(err) => json!({
                "status": "failed",
                "error": anda_kip::ErrorObject::from(err),
            }),
        };
        return Ok(ct.response(out).into_response());
    }

    if let Some(raw_req) = input.request {
        let req: anda_kip::Request = match serde_json::from_value(raw_req) {
            Ok(req) => req,
            Err(err) => {
                return Ok(ct
                    .response(json!({
                        "status": "failed",
                        "error": {
                            "code": "InvalidRequestEnvelope",
                            "message": err.to_string(),
                        }
                    }))
                    .into_response());
            }
        };
        let response = anda_kip::execute_request(&session, &req).await;
        return Ok(ct.response(response).into_response());
    }

    if let Some(command) = input.command {
        let mut req = anda_kip::Request::single(command);
        req.parameters = input.parameters;
        let response = anda_kip::execute_request(&session, &req).await;
        return Ok(ct.response(response).into_response());
    }

    Ok(ct
        .response(json!({ "ok": true, "grant_id": grant_id }))
        .into_response())
}

#[derive(Deserialize)]
struct PutArtifactInput {
    content: Json,
    #[serde(default)]
    source_refs: Vec<String>,
    #[serde(default)]
    principal: Option<String>,
}

/// POST /admin/{space_id}/conformance/put_artifact
pub async fn post_conformance_put_artifact(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    AppBytes(body): AppBytes,
) -> Result<Response, AppError> {
    let input: PutArtifactInput = parse_object(&ct, &body, "expected JSON object")?;
    let space = load_space(&app, &space_id).await?;
    let nexus = space.memory.nexus();
    let session = match input.principal {
        Some(ref principal_id) => nexus.session(AuthContext::principal(principal_id.clone())),
        None => nexus.system_session(),
    };
    let out = match session
        .put_artifact(DEFAULT_SPACE, input.content, input.source_refs)
        .await
    {
        Ok(pin) => json!({ "status": "succeeded", "pin": pin }),
        Err(err) => json!({ "status": "failed", "error": anda_kip::ErrorObject::from(err) }),
    };
    Ok(ct.response(out).into_response())
}

#[derive(Deserialize)]
struct CapsuleImportInput {
    capsule: Json,
    #[serde(default)]
    isolate: bool,
    #[serde(default)]
    principal: Option<String>,
}

/// POST /admin/{space_id}/conformance/capsule_import
pub async fn post_conformance_capsule_import(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    AppBytes(body): AppBytes,
) -> Result<Response, AppError> {
    let input: CapsuleImportInput = parse_object(&ct, &body, "expected JSON object")?;
    let space = load_space(&app, &space_id).await?;
    let capsule: anda_kip::Capsule = match serde_json::from_value(input.capsule) {
        Ok(capsule) => capsule,
        Err(err) => {
            return Ok(ct
                .response(json!({
                    "status": "failed",
                    "error": { "code": "ConstraintViolation", "message": err.to_string() },
                }))
                .into_response());
        }
    };
    let nexus = space.memory.nexus();
    let session = match input.principal {
        Some(ref principal_id) => nexus.session(AuthContext::principal(principal_id.clone())),
        None => nexus.system_session(),
    };
    let out = match session
        .import_capsule(DEFAULT_SPACE, &capsule, input.isolate)
        .await
    {
        Ok(report) => json!({ "status": "succeeded", "report": report.to_json(false) }),
        Err(err) => json!({ "status": "failed", "error": anda_kip::ErrorObject::from(err) }),
    };
    Ok(ct.response(out).into_response())
}

#[derive(Deserialize)]
struct SchemaClosureInput {
    package: Json,
    #[serde(default)]
    verify_artifact: bool,
}

/// POST /admin/{space_id}/conformance/schema_closure
pub async fn post_conformance_schema_closure(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    AppBytes(body): AppBytes,
) -> Result<Response, AppError> {
    let input: SchemaClosureInput = parse_object(&ct, &body, "expected JSON object")?;
    let _space = load_space(&app, &space_id).await?;
    if input.verify_artifact
        && let Err(err) = contracts::verify_artifact(&input.package)
    {
        return Ok(ct
            .response(json!({
                "status": "failed",
                "error": anda_kip::ErrorObject::from(err),
            }))
            .into_response());
    }
    let raw = serde_json::to_string(&input.package).map_err(AppError::service)?;
    let package = match SchemaPackage::parse(&raw) {
        Ok(package) => package,
        Err(err) => {
            return Ok(ct
                .response(json!({
                    "status": "failed",
                    "error": anda_kip::ErrorObject::from(err),
                }))
                .into_response());
        }
    };
    let out = match contracts::validate_package(&package) {
        Ok(()) => json!({ "status": "succeeded" }),
        Err(err) => json!({
            "status": "failed",
            "error": anda_kip::ErrorObject::from(err),
        }),
    };
    Ok(ct.response(out).into_response())
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum HostControlInput {
    SetFlags {
        #[serde(default)]
        withhold_recording_repair: Option<bool>,
        #[serde(default)]
        unserved_failures_channel: Option<bool>,
        #[serde(default)]
        pause_forget_host_scrub: Option<bool>,
        #[serde(default)]
        simulate_index_lag: Option<bool>,
    },
    SuppressSources {
        keys: Vec<String>,
    },
    ArmWatch {
        watch_id: String,
    },
    SweepWatches,
    RaiseDueCommitments {
        now_ms: u64,
    },
    MemoryAs {
        namespace: String,
        #[serde(default)]
        owner: bool,
        request: Json,
    },
    ReceiptViewAs {
        namespace: String,
        receipt_ref: String,
    },
    StageAs {
        namespace: String,
        input: crate::memory_interface::StageSourceInput,
    },
    ConfigureCapabilities {
        bundles: Vec<String>,
        #[serde(default)]
        durable_brain_runtime: bool,
        #[serde(default)]
        receiver_fencing: bool,
    },
    SetEvaluationPolicy {
        #[serde(default)]
        expected_version: u64,
        policy: anda_kip::cognitive::EvaluationPolicy,
    },
    LeaseTask {
        #[serde(default)]
        principal: Option<String>,
        task_ref: String,
        expected_version: u64,
        expires_at: String,
    },
    RegisterFencedReceiver {
        resource: String,
        #[serde(default = "default_fence_one")]
        initial_fence: u64,
    },
    AdmitFencedDispatch {
        principal: String,
        task_ref: String,
        attempt_ref: String,
        fencing_token: u64,
        request: crate::memory_interface::FencedActionRequest,
    },
    AdvanceReceiverEpoch {
        resource: String,
        fence: u64,
    },
    DeliverFencedDispatch {
        permit: crate::memory_interface::FencedPermit,
        request: crate::memory_interface::FencedActionRequest,
        now: String,
    },
    InspectFencedReceiver {
        resource: String,
    },
}

fn default_fence_one() -> u64 {
    1
}

/// POST /admin/{space_id}/conformance/host_control
pub async fn post_conformance_host_control(
    State(app): State<AppState>,
    AppPath(space_id): AppPath<String>,
    Accept(ct, _): Accept,
    AppBytes(body): AppBytes,
) -> Result<Response, AppError> {
    let input: HostControlInput = parse_object(&ct, &body, "expected JSON object")?;
    let space = load_space(&app, &space_id).await?;
    let out = match input {
        HostControlInput::SetFlags {
            withhold_recording_repair,
            unserved_failures_channel,
            pause_forget_host_scrub,
            simulate_index_lag,
        } => {
            space.set_conformance_flags(
                withhold_recording_repair,
                unserved_failures_channel,
                pause_forget_host_scrub,
                simulate_index_lag,
            );
            json!({ "status": "succeeded" })
        }
        HostControlInput::SuppressSources { keys } => {
            let set: BTreeSet<String> = keys.into_iter().collect();
            space
                .suppress_sources(&set)
                .await
                .map_err(|e| AppError::bad_request(e.to_string()))?;
            json!({ "status": "succeeded" })
        }
        HostControlInput::ArmWatch { watch_id } => {
            let id: anda_cognitive_nexus::ElementId = watch_id
                .parse()
                .map_err(|e: anda_kip::KipError| AppError::bad_request(e.to_string()))?;
            let version = space
                .memory
                .nexus()
                .store
                .get_element(id)
                .await
                .map_err(|e| AppError::bad_request(e.to_string()))?
                .version();
            let result = crate::cognitive::MemoryRuntimeTool::new(
                space.memory.clone(),
                #[cfg(feature = "autonomous")]
                space.attention(),
            )
            .execute(
                crate::cognitive::RuntimeArgs {
                    operation: "arm_watch".into(),
                    target_ref: Some(watch_id),
                    expected_version: Some(version),
                    content: None,
                },
                true,
            )
            .await
            .map_err(AppError::service)?;
            json!({ "status": "succeeded", "result": result })
        }
        HostControlInput::SweepWatches => {
            let settlement = crate::settlement::sweep_watches(space.as_ref()).await;
            json!({ "status": "succeeded", "result": settlement })
        }
        HostControlInput::RaiseDueCommitments { now_ms } => {
            let settlement = crate::settlement::raise_due_commitments(space.as_ref(), now_ms).await;
            json!({ "status": "succeeded", "result": settlement })
        }
        HostControlInput::MemoryAs {
            namespace,
            owner,
            request,
        } => {
            let incoming: IncomingRequest = serde_json::from_value(request)
                .map_err(|e| AppError::bad_request(e.to_string()))?;
            let response = match incoming.resolve() {
                Ok(req) => space.memory_request(&namespace, owner, req).await,
                Err(resp) => resp,
            };
            serde_json::to_value(response).map_err(AppError::service)?
        }
        HostControlInput::ReceiptViewAs {
            namespace,
            receipt_ref,
        } => match space.memory_receipt_view(&namespace, &receipt_ref).await {
            Ok(view) => json!({ "status": "succeeded", "result": view }),
            Err(err) => json!({
                "status": "failed",
                "error": anda_kip::ErrorObject::from(err),
            }),
        },
        HostControlInput::StageAs { namespace, input } => {
            match space.stage_memory_source(&namespace, input).await {
                Ok(staged) => json!({ "status": "succeeded", "result": staged }),
                Err(err) => json!({
                    "status": "failed",
                    "error": anda_kip::ErrorObject::from(err),
                }),
            }
        }
        HostControlInput::ConfigureCapabilities {
            bundles,
            durable_brain_runtime,
            receiver_fencing,
        } => match space
            .configure_memory_runtime(bundles, durable_brain_runtime, receiver_fencing)
            .await
        {
            Ok(desc) => json!({ "status": "succeeded", "descriptor": desc }),
            Err(err) => json!({
                "status": "failed",
                "error": anda_kip::ErrorObject::from(err),
            }),
        },
        HostControlInput::SetEvaluationPolicy {
            expected_version,
            policy,
        } => match space
            .memory
            .nexus()
            .system_session()
            .set_evaluation_policy(DEFAULT_SPACE, expected_version, policy)
            .await
        {
            Ok(row) => json!({
                "status": "succeeded",
                "version": row.version,
                "policy": row.value,
            }),
            Err(err) => json!({
                "status": "failed",
                "error": anda_kip::ErrorObject::from(err),
            }),
        },
        HostControlInput::LeaseTask {
            principal,
            task_ref,
            expected_version,
            expires_at,
        } => {
            let nexus = space.memory.nexus();
            let session = match principal {
                Some(p) => nexus.session(AuthContext::principal(p)),
                None => nexus.system_session(),
            };
            match session
                .lease_task(DEFAULT_SPACE, &task_ref, expected_version, &expires_at)
                .await
            {
                Ok(res) => json!({ "status": "succeeded", "result": res }),
                Err(err) => json!({
                    "status": "failed",
                    "error": anda_kip::ErrorObject::from(err),
                }),
            }
        }
        HostControlInput::RegisterFencedReceiver {
            resource,
            initial_fence,
        } => match space
            .register_fenced_receiver(resource, initial_fence)
            .await
        {
            Ok(res) => json!({ "status": "succeeded", "result": res }),
            Err(err) => json!({
                "status": "failed",
                "error": anda_kip::ErrorObject::from(err),
            }),
        },
        HostControlInput::AdmitFencedDispatch {
            principal,
            task_ref,
            attempt_ref,
            fencing_token,
            request,
        } => match space
            .admit_fenced_dispatch(principal, task_ref, attempt_ref, fencing_token, request)
            .await
        {
            Ok(res) => json!({ "status": "succeeded", "result": res }),
            Err(err) => json!({
                "status": "failed",
                "error": anda_kip::ErrorObject::from(err),
            }),
        },
        HostControlInput::AdvanceReceiverEpoch { resource, fence } => {
            match space.advance_fenced_receiver_epoch(resource, fence).await {
                Ok(res) => json!({ "status": "succeeded", "result": res }),
                Err(err) => json!({
                    "status": "failed",
                    "error": anda_kip::ErrorObject::from(err),
                }),
            }
        }
        HostControlInput::DeliverFencedDispatch {
            permit,
            request,
            now,
        } => match space.deliver_fenced_dispatch(permit, request, now).await {
            Ok(res) => json!({ "status": "succeeded", "result": res }),
            Err(err) => json!({
                "status": "failed",
                "error": anda_kip::ErrorObject::from(err),
            }),
        },
        HostControlInput::InspectFencedReceiver { resource } => {
            match space.inspect_fenced_receiver(&resource).await {
                Ok(res) => json!({ "status": "succeeded", "result": res }),
                Err(err) => json!({
                    "status": "failed",
                    "error": anda_kip::ErrorObject::from(err),
                }),
            }
        }
    };
    Ok(ct.response(out).into_response())
}
