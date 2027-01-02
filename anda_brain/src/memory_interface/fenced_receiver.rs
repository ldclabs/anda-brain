//! Durable effect-owning fenced receiver and Space runtime capability configuration
//! (`KIP-2.0-Brain-Runtime.md §4`, `KIP2-REL-007`).
//!
//! Linearizes external action acceptance at the effect-owning receiver:
//! 1. Sender-side native dispatch admission runs through `anda_cognitive_nexus`
//!    (`Session::enqueue_dispatch` + `Session::begin_dispatch`), checking the
//!    `SleepTask`'s live `LeaseState.fencing_token`, expiry, `AttemptRecord`,
//!    `DecisionRecord`, `selection_policy` artifact, and `DependencyBasis`.
//! 2. The authenticated receiver binding issues a resource- and payload-bound
//!    `FencedPermit` persisted in the Space's durable `Journal`.
//! 3. At receiver delivery (`deliver_fenced_dispatch`), the receiver atomically
//!    verifies the authentic permit, resource binding, current authoritative
//!    fencing epoch, permit expiry, and canonical request digest, deduplicating
//!    accepted `(resource, attempt_id)` effects across retries and restarts.

use super::*;
use anda_cognitive_nexus::{
    content_digest, governance::AuthContext, meta::HostCapabilities, nexus::DEFAULT_SPACE,
    schema::contracts,
};
use anda_kip::cognitive::{ArtifactPin, DispatchRequest};
use object_store::PutMode;
use std::collections::BTreeMap;

const RUNTIME_CAPS_KEY: &str = "runtime-capabilities/v1";
const RECEIVER_STATE_PREFIX: &str = "fenced-receiver/v1/resources";
const RECEIVER_PERMIT_PREFIX: &str = "fenced-receiver/v1/permits";

/// Persisted Space-level Memory Interface & Brain Runtime capability selection.
/// Unconfigured Spaces default to `memory_basic` only (MI §2).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedRuntimeCapabilities {
    pub bundles: Vec<Bundle>,
    pub durable_brain_runtime: bool,
    pub receiver_fencing: bool,
}

/// Request payload delivered to an effect-owning fenced receiver.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FencedActionRequest {
    pub resource: String,
    pub attempt_id: String,
    pub payload: Json,
}

/// Authenticated resource-, epoch-, expiry- and payload-bound receiver permit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FencedPermit {
    pub permit_id: String,
    pub resource: String,
    pub attempt_id: String,
    pub attempt_ref: String,
    pub task_ref: String,
    pub fence: u64,
    pub expires_at: String,
    pub request_digest: String,
    pub receiver_binding: ArtifactPin,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppliedEffect {
    request_digest: String,
    request: FencedActionRequest,
    fence: u64,
    applied_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiverResourceState {
    resource: String,
    epoch: u64,
    receiver_binding: ArtifactPin,
    dispatch_contract: Json,
    effects: BTreeMap<String, AppliedEffect>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReceiverInspection {
    pub resource: String,
    pub epoch: u64,
    pub external_effect_count: usize,
}

fn resource_key(resource: &str) -> Result<String, KipError> {
    if resource.is_empty() || resource.len() > 256 || resource.chars().any(char::is_control) {
        return Err(KipError::constraint_violation(
            "invalid receiver resource name",
        ));
    }
    let digest = content_digest(&json!(resource))?;
    Ok(format!("{RECEIVER_STATE_PREFIX}/{}", &digest[7..]))
}

fn permit_key(permit_id: &str) -> Result<String, KipError> {
    if permit_id.is_empty()
        || permit_id.len() > 128
        || !permit_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(KipError::not_authorized(
            "invalid receiver permit identifier",
        ));
    }
    Ok(format!("{RECEIVER_PERMIT_PREFIX}/{permit_id}"))
}

impl Space {
    /// Restores persisted Space runtime capabilities onto `nexus` during Space load.
    pub(crate) async fn restore_persisted_capabilities(&self) -> Result<(), BoxError> {
        if let Some(saved) = self
            .memory_interface
            .journal
            .read::<PersistedRuntimeCapabilities>(RUNTIME_CAPS_KEY)
            .await?
        {
            let mut desc = descriptor(self.id());
            desc.bundles = saved.value.bundles;
            self.memory
                .nexus()
                .set_host_capabilities(HostCapabilities {
                    memory_interface: Some(desc),
                    durable_brain_runtime: saved.value.durable_brain_runtime,
                    receiver_fencing: saved.value.receiver_fencing,
                })?;
        }
        Ok(())
    }

    /// Configures and persists this Space's advertised Memory Interface levels
    /// and Brain Runtime capabilities after validating them against the underlying
    /// `anda_cognitive_nexus` engine.
    pub async fn configure_memory_runtime(
        &self,
        bundle_names: Vec<String>,
        durable_brain_runtime: bool,
        receiver_fencing: bool,
    ) -> Result<Descriptor, KipError> {
        let mut bundles = Vec::with_capacity(bundle_names.len());
        for name in bundle_names {
            let Some(b) = Bundle::from_wire(&name) else {
                return Err(KipError::unsupported_capability(format!(
                    "unknown memory level {name}"
                )));
            };
            bundles.push(b);
        }
        let mut desc = descriptor(self.id());
        desc.bundles = bundles.clone();
        let host = HostCapabilities {
            memory_interface: Some(desc.clone()),
            durable_brain_runtime,
            receiver_fencing,
        };
        self.memory.nexus().set_host_capabilities(host)?;

        let persisted = PersistedRuntimeCapabilities {
            bundles,
            durable_brain_runtime,
            receiver_fencing,
        };
        let existing = self
            .memory_interface
            .journal
            .read::<PersistedRuntimeCapabilities>(RUNTIME_CAPS_KEY)
            .await
            .map_err(kip_error)?;
        let mode = existing.map_or(PutMode::Create, |v| PutMode::Update(v.version));
        self.memory_interface
            .journal
            .put(RUNTIME_CAPS_KEY, &persisted, mode)
            .await
            .map_err(kip_error)?;
        Ok(desc)
    }

    /// Registers an effect-owning fenced receiver for `resource` with a validated
    /// `DispatchContract` (`guarantee: "receiver_fenced"`).
    pub async fn register_fenced_receiver(
        &self,
        resource: String,
        initial_fence: u64,
    ) -> Result<Json, KipError> {
        if !self.memory.nexus().host_capabilities().receiver_fencing {
            return Err(KipError::unsupported_capability(
                "receiver_fencing is not enabled on this Space",
            ));
        }
        let key = resource_key(&resource)?;
        let nexus = self.memory.nexus();
        let binding_doc = json!({
            "format": "anda-brain:fenced-receiver-v1",
            "space_id": self.id(),
            "resource": resource,
        });
        let binding_pin = nexus
            .system_session()
            .put_artifact(DEFAULT_SPACE, binding_doc, vec![])
            .await?;
        let dispatch_contract = json!({
            "guarantee": "receiver_fenced",
            "linearization_point": "receiver_acceptance",
            "receiver_binding": binding_pin,
        });
        contracts::validate_value(
            &json!({"$ref": "urn:kip:2.0:schema:cognitive-records#/$defs/DispatchContract"}),
            &dispatch_contract,
        )?;

        let _guard = self.memory_interface.gate.lock().await;
        let existing = self
            .memory_interface
            .journal
            .read::<ReceiverResourceState>(&key)
            .await
            .map_err(kip_error)?;
        let state = ReceiverResourceState {
            resource,
            epoch: existing
                .as_ref()
                .map_or(initial_fence, |old| old.value.epoch.max(initial_fence)),
            receiver_binding: binding_pin.clone(),
            dispatch_contract: dispatch_contract.clone(),
            effects: existing
                .as_ref()
                .map(|old| old.value.effects.clone())
                .unwrap_or_default(),
        };
        let mode = existing.map_or(PutMode::Create, |v| PutMode::Update(v.version));
        self.memory_interface
            .journal
            .put(&key, &state, mode)
            .await
            .map_err(kip_error)?;
        Ok(json!({
            "receiver_binding": binding_pin,
            "dispatch_contract": dispatch_contract,
            "epoch": state.epoch,
        }))
    }

    /// Performs sender-side native dispatch admission (`enqueue_dispatch` +
    /// `begin_dispatch`) under `principal`, mints a durable resource- and
    /// payload-bound `FencedPermit`, and returns before receiver acceptance.
    pub async fn admit_fenced_dispatch(
        &self,
        principal: String,
        task_ref: String,
        attempt_ref: String,
        fencing_token: u64,
        request: FencedActionRequest,
    ) -> Result<Json, KipError> {
        if !self.memory.nexus().host_capabilities().receiver_fencing {
            return Err(KipError::unsupported_capability(
                "receiver_fencing is not enabled on this Space",
            ));
        }
        let rkey = resource_key(&request.resource)?;
        let receiver = self
            .memory_interface
            .journal
            .read::<ReceiverResourceState>(&rkey)
            .await
            .map_err(kip_error)?
            .ok_or_else(|| {
                KipError::not_found_or_not_visible("fenced receiver not registered for resource")
            })?
            .value;

        let nexus = self.memory.nexus();
        let session = nexus.session(AuthContext::principal(principal));

        // Verify the request matches the AttemptRecord's committed selection_policy.
        let attempt_el = nexus.store.get_element(attempt_ref.parse()?).await?;
        let attempt_view = anda_cognitive_nexus::view::render(&attempt_el);
        let attempt_rec = &attempt_view["facets"][profile!("AttemptRecord")];
        if attempt_rec["attempt_id"].as_str() != Some(request.attempt_id.as_str()) {
            return Err(KipError::constraint_violation(
                "request attempt_id does not match committed AttemptRecord",
            ));
        }
        let selection_pin: ArtifactPin =
            serde_json::from_value(attempt_rec["selection_policy"].clone())
                .map_err(|e| KipError::constraint_violation(e.to_string()))?;
        let selection_doc = session.read_artifact(DEFAULT_SPACE, &selection_pin).await?;
        if selection_doc.get("request") != Some(&json!(request)) {
            return Err(KipError::not_authorized(
                "dispatch request differs from committed selection_policy",
            ));
        }

        let enqueued = session
            .enqueue_dispatch(
                DEFAULT_SPACE,
                DispatchRequest {
                    attempt_ref: attempt_ref.clone(),
                    task_ref: task_ref.clone(),
                    fencing_token,
                    supports_idempotency: true,
                    supports_outcome_lookup: true,
                },
            )
            .await?;
        let version = enqueued["version"]
            .as_u64()
            .ok_or_else(|| KipError::internal_error("missing dispatch control version"))?;
        let admitted = session
            .begin_dispatch(DEFAULT_SPACE, &request.attempt_id, version, fencing_token)
            .await?;
        if admitted["action"].as_str() != Some("dispatch") {
            return Err(KipError::precondition_failed(format!(
                "native dispatch admission did not authorize dispatch: {admitted}"
            )));
        }

        let task_el = nexus.store.get_element(task_ref.parse()?).await?;
        let task_view = anda_cognitive_nexus::view::render(&task_el);
        let lease = &task_view["facets"][profile!("LeaseState")];
        let live_fence = lease["fencing_token"].as_u64().unwrap_or(0);
        let expires_at = lease["expires_at"]
            .as_str()
            .ok_or_else(|| KipError::constraint_violation("task lease missing expires_at"))?
            .to_string();
        if live_fence != fencing_token {
            return Err(KipError::version_conflict("task lease fence changed"));
        }

        let request_digest = content_digest(&json!(request))?;
        let permit_seed = content_digest(&json!({
            "resource": request.resource,
            "attempt_id": request.attempt_id,
            "fence": live_fence,
            "expires_at": expires_at,
            "request_digest": request_digest,
        }))?;
        let permit_id = format!("prm-{}", &permit_seed[7..39]);
        let permit = FencedPermit {
            permit_id: permit_id.clone(),
            resource: request.resource,
            attempt_id: request.attempt_id,
            attempt_ref,
            task_ref,
            fence: live_fence,
            expires_at,
            request_digest,
            receiver_binding: receiver.receiver_binding,
        };

        let pkey = permit_key(&permit_id)?;
        let existing_p = self
            .memory_interface
            .journal
            .read::<FencedPermit>(&pkey)
            .await
            .map_err(kip_error)?;
        let pmode = existing_p.map_or(PutMode::Create, |v| PutMode::Update(v.version));
        self.memory_interface
            .journal
            .put(&pkey, &permit, pmode)
            .await
            .map_err(kip_error)?;

        Ok(json!({
            "admitted": admitted,
            "permit": permit,
        }))
    }

    /// Advances the authoritative fencing epoch at the effect-owning receiver
    /// (for example when a worker takeover lease reaches the receiver).
    pub async fn advance_fenced_receiver_epoch(
        &self,
        resource: String,
        fence: u64,
    ) -> Result<Json, KipError> {
        let key = resource_key(&resource)?;
        let _guard = self.memory_interface.gate.lock().await;
        let current = self
            .memory_interface
            .journal
            .read::<ReceiverResourceState>(&key)
            .await
            .map_err(kip_error)?
            .ok_or_else(|| {
                KipError::not_found_or_not_visible("fenced receiver not registered for resource")
            })?;
        if fence < current.value.epoch {
            return Err(KipError::version_conflict(
                "receiver fencing epoch cannot move backwards",
            ));
        }
        let mut updated = current.value;
        updated.epoch = fence;
        self.memory_interface
            .journal
            .put(&key, &updated, PutMode::Update(current.version))
            .await
            .map_err(kip_error)?;
        Ok(json!({ "resource": resource, "epoch": updated.epoch }))
    }

    /// Atomically verifies an authenticated `FencedPermit`, the current fencing
    /// epoch, permit expiry, resource binding, and request digest, then applies
    /// or idempotently replays the external effect.
    pub async fn deliver_fenced_dispatch(
        &self,
        permit: FencedPermit,
        request: FencedActionRequest,
        now: String,
    ) -> Result<Json, KipError> {
        anda_kip::timestamp::parse(&now, "receiver now")?;
        anda_kip::timestamp::parse(&permit.expires_at, "permit expires_at")?;

        let _guard = self.memory_interface.gate.lock().await;
        let rkey = resource_key(&request.resource)?;
        let current = self
            .memory_interface
            .journal
            .read::<ReceiverResourceState>(&rkey)
            .await
            .map_err(kip_error)?
            .ok_or_else(|| {
                KipError::version_conflict("receiver has no authoritative epoch for resource")
            })?;

        // 1. Verify authentic host-issued permit record (prevents forged permits).
        let pkey = permit_key(&permit.permit_id)?;
        let issued = self
            .memory_interface
            .journal
            .read::<FencedPermit>(&pkey)
            .await
            .map_err(kip_error)?
            .ok_or_else(|| KipError::not_authorized("unrecognized or forged receiver permit"))?
            .value;
        if issued != permit || permit.receiver_binding != current.value.receiver_binding {
            return Err(KipError::not_authorized(
                "permit does not match authentic issued receiver binding",
            ));
        }

        // 2. Check resource binding, attempt identity, current fencing epoch, and expiry.
        if permit.resource != request.resource
            || permit.attempt_id != request.attempt_id
            || permit.fence != current.value.epoch
            || now.as_str() >= permit.expires_at.as_str()
        {
            return Err(KipError::version_conflict(
                "stale fence, expired permit, or resource mismatch rejected by receiver",
            ));
        }

        // 3. Check request payload integrity against both the permit and any prior effect.
        let req_digest = content_digest(&json!(request))?;
        if let Some(previous) = current.value.effects.get(&request.attempt_id) {
            if previous.request_digest != req_digest {
                return Err(KipError::new(
                    KipErrorCode::IdempotencyConflict,
                    "changed payload cannot reuse an applied attempt_id at receiver",
                ));
            }
            if req_digest != permit.request_digest {
                return Err(KipError::not_authorized(
                    "request payload differs from permit digest",
                ));
            }
            return Ok(json!({
                "delivery": "replayed",
                "external_effect_count": current.value.effects.len(),
                "epoch": current.value.epoch,
            }));
        }
        if req_digest != permit.request_digest {
            return Err(KipError::not_authorized(
                "request payload differs from permit digest",
            ));
        }

        let mut updated = current.value;
        updated.effects.insert(
            request.attempt_id.clone(),
            AppliedEffect {
                request_digest: req_digest,
                request,
                fence: permit.fence,
                applied_at: now,
            },
        );
        let count = updated.effects.len();
        let epoch = updated.epoch;
        self.memory_interface
            .journal
            .put(&rkey, &updated, PutMode::Update(current.version))
            .await
            .map_err(kip_error)?;

        Ok(json!({
            "delivery": "applied",
            "external_effect_count": count,
            "epoch": epoch,
        }))
    }

    /// Reads durable receiver effect state from persistent storage.
    pub async fn inspect_fenced_receiver(
        &self,
        resource: &str,
    ) -> Result<ReceiverInspection, KipError> {
        let rkey = resource_key(resource)?;
        let state = self
            .memory_interface
            .journal
            .read::<ReceiverResourceState>(&rkey)
            .await
            .map_err(kip_error)?;
        Ok(match state {
            Some(s) => ReceiverInspection {
                resource: resource.to_string(),
                epoch: s.value.epoch,
                external_effect_count: s.value.effects.len(),
            },
            None => ReceiverInspection {
                resource: resource.to_string(),
                epoch: 0,
                external_effect_count: 0,
            },
        })
    }
}
