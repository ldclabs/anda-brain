use anda_core::BoxError;
use cose2::{Key as CoseKey, Label, iana};
use ed25519_dalek::VerifyingKey;
use ic_auth_types::ByteBufB64;
use std::str::FromStr;

/// A Cognitive Memory Profile symbol: `profile!("Watch")` is
/// `kip://profiles/cognitive-memory@2.0.0/Watch`, `profile!()` the prefix.
/// One spelling, so a package bump is one edit; the reference alone does not
/// identify a draft revision, the bundled content digest does.
macro_rules! profile {
    () => {
        "kip://profiles/cognitive-memory@2.0.0/"
    };
    ($symbol:literal) => {
        concat!("kip://profiles/cognitive-memory@2.0.0/", $symbol)
    };
}

/// The Cognitive Memory Profile prefix every Profile symbol lives under.
#[cfg(any(test, feature = "autonomous", feature = "experiments"))]
pub(crate) const PROFILE: &str = profile!();

/// Polls `future` behind a type-erased box, as an inlining barrier.
///
/// An optimizer inlines an async function's state machine into its only
/// caller, and the merged poll frame keeps a separate slot for every await it
/// absorbed: in an Anda Bot development build (dependencies at opt-level 1),
/// one agent turn that opened a Memory Interface session briefing reached
/// 2 MiB, the default worker stack. A virtual call cannot be inlined, so the
/// caller's frame stays its own size. Use it where a subsystem is entered,
/// not on every await.
pub(crate) fn boxed<'a, T>(
    future: impl Future<Output = T> + Send + 'a,
) -> anda_core::BoxFut<'a, T> {
    Box::pin(future)
}

#[cfg(feature = "autonomous")]
pub mod action;
pub mod agents;
pub mod assess;
#[cfg(feature = "autonomous")]
pub mod attention;
pub(crate) mod authz;
pub(crate) mod cognitive;
#[cfg(feature = "autonomous")]
pub mod consequence;
pub(crate) mod cwt;
pub(crate) mod engine_memory;
pub mod handler;
pub(crate) mod kip;
pub(crate) mod kip_reference;
#[cfg(feature = "learning")]
pub mod learning;
#[cfg(feature = "autonomous")]
pub mod runtime_api;

mod model_budget;
mod persisted;
mod runtime;
#[cfg(feature = "experiments")]
pub use space::experiments;
#[path = "learning/journal.rs"]
pub(crate) mod journal;
pub(crate) mod ledger;
#[cfg(test)]
mod legacy_upgrade;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod memory_interface;
#[cfg(feature = "experiments")]
pub mod mib_backend;
pub mod payload;
pub mod product;
pub mod recall_budget;
#[cfg(feature = "autonomous")]
pub mod recall_receipt;
pub(crate) mod settlement;
pub mod space;
#[cfg(test)]
pub(crate) mod testkit;
pub mod types;
pub(crate) mod unavailable;
pub(crate) mod vocabulary;
#[cfg(feature = "wiki")]
pub(crate) mod wiki;

pub fn parse_ed25519_pubkeys(input: &str) -> Result<Vec<VerifyingKey>, BoxError> {
    if input.is_empty() {
        return Ok(vec![]);
    }

    input
        .split(',')
        .map(|item| match parse_ed25519_pubkey(item.trim()) {
            Some(key) => Ok(key),
            None => Err("invalid ED25519_PUBKEYS entry".into()),
        })
        .collect::<Result<Vec<_>, _>>()
}

fn parse_ed25519_pubkey(input: &str) -> Option<VerifyingKey> {
    let data = ByteBufB64::from_str(input).ok()?;

    if let Ok(bytes) = <&[u8; 32]>::try_from(data.as_slice()) {
        return VerifyingKey::from_bytes(bytes).ok();
    }

    let cose_key = CoseKey::from_slice(data.as_slice()).ok()?;
    if cose_key.kty().ok()? != Some(Label::Int(iana::KeyTypeOKP)) {
        return None;
    }
    let public_key = cose_key.get_bytes(iana::OKPKeyParameterX).ok()??;
    VerifyingKey::from_bytes(public_key.try_into().ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::parse_ed25519_pubkeys;

    #[test]
    fn profile_prefix_names_the_bundled_package() {
        assert_eq!(
            super::PROFILE,
            format!("{}/", anda_cognitive_nexus::profiles::COGNITIVE_MEMORY_REF)
        );
        assert_eq!(profile!("Watch"), format!("{}Watch", super::PROFILE));
    }
    use cose2::{Key as CoseKey, iana};
    use ic_auth_types::ByteBufB64;

    fn ed25519_basepoint_bytes() -> [u8; 32] {
        let mut bytes = [0x66; 32];
        bytes[0] = 0x58;
        bytes
    }

    #[test]
    fn parse_ed25519_pubkeys_allows_empty_input() {
        let keys = parse_ed25519_pubkeys("").unwrap();

        assert!(keys.is_empty());
    }

    #[test]
    fn parse_ed25519_pubkeys_accepts_raw_keys_and_trims_items() {
        let key_bytes = ed25519_basepoint_bytes();
        let encoded = ByteBufB64(key_bytes.to_vec()).to_string();
        let keys = parse_ed25519_pubkeys(&format!(" {encoded} , {encoded} ")).unwrap();

        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].to_bytes(), key_bytes);
        assert_eq!(keys[1].to_bytes(), key_bytes);
    }

    #[test]
    fn parse_ed25519_pubkeys_accepts_cose_key_entries() {
        let key_bytes = ed25519_basepoint_bytes();
        let mut cose_key = CoseKey::new();
        cose_key.set_kty(iana::KeyTypeOKP);
        cose_key.insert(iana::OKPKeyParameterX, key_bytes.to_vec());
        let encoded = ByteBufB64(cose_key.to_vec().unwrap()).to_string();

        let keys = parse_ed25519_pubkeys(&encoded).unwrap();

        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].to_bytes(), key_bytes);
    }

    #[test]
    fn parse_ed25519_pubkeys_rejects_invalid_entries() {
        let short_key = ByteBufB64(vec![1, 2, 3]).to_string();

        assert!(parse_ed25519_pubkeys("not base64").is_err());
        assert!(parse_ed25519_pubkeys(&short_key).is_err());
        assert!(parse_ed25519_pubkeys(" ").is_err());
    }
}
