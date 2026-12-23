//! Bearer CWT verification: a COSE_Sign1 message over CWT claims, signed by one
//! of the configured Ed25519 keys.

use anda_core::BoxError;
use cose2::{
    Label, Sign1Message,
    cwt::{Claims, NumericDate},
    iana,
};
use ed25519_dalek::{Signature, VerifyingKey};
use std::cmp::Ordering;

/// Clock skew tolerated on `exp` and `nbf`, in seconds.
const CLOCK_SKEW_SECS: i128 = 5 * 60;

/// Verifies a tagged or untagged COSE_Sign1 CWT and returns its claims.
///
/// The token must name the `EdDSA` or `Ed25519` algorithm, carry a signature
/// from one of `trusted_keys` and no critical header, and be inside its validity
/// window. `exp` and `nbf` are optional: a token without `exp` does not expire.
pub(crate) fn verify_cwt(
    token: &[u8],
    trusted_keys: &[VerifyingKey],
    now_secs: u64,
) -> Result<Claims, BoxError> {
    let invalid = |err| format!("invalid COSE sign1 token: {err}");
    let message = Sign1Message::from_slice(token).map_err(invalid)?;
    message
        .protected
        .ensure_crit_understood(&[])
        .map_err(invalid)?;
    match message.protected.alg().map_err(invalid)? {
        Some(Label::Int(iana::AlgorithmEdDSA | iana::AlgorithmEd25519)) => {}
        alg => return Err(format!("unsupported algorithm: {alg:?}").into()),
    }

    let payload = message
        .payload
        .as_deref()
        .ok_or("missing COSE sign1 payload")?;
    let signed =
        Sign1Message::to_be_signed(message.protected_raw(), &[], payload).map_err(invalid)?;
    let signature = Signature::from_slice(message.signature())?;
    if !trusted_keys
        .iter()
        .any(|key| key.verify_strict(&signed, &signature).is_ok())
    {
        return Err("ed25519 signature verification failed".into());
    }

    let claims = Claims::from_slice(payload).map_err(|err| format!("invalid claims: {err}"))?;
    let now = i128::from(now_secs);
    if let Some(exp) = claims.expiration
        && exp.compare(NumericDate::Integer(now - CLOCK_SKEW_SECS)) != Some(Ordering::Greater)
    {
        return Err("token expired".into());
    }
    if let Some(nbf) = claims.not_before
        && nbf.compare(NumericDate::Integer(now + CLOCK_SKEW_SECS)) == Some(Ordering::Greater)
    {
        return Err("token not yet valid".into());
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::signing_key;
    use ed25519_dalek::{Signer, SigningKey};

    const NOW: u64 = 1_800_000_000;

    fn sign(message: &mut Sign1Message, alg: i64, key: &SigningKey) -> Vec<u8> {
        let signed = message
            .prepare_signature(Some(Label::Int(alg)), None, None)
            .unwrap();
        message.set_signature(key.sign(&signed).to_bytes()).unwrap();
        message.to_vec().unwrap()
    }

    fn token(claims: Claims, alg: i64, key: &SigningKey) -> Vec<u8> {
        let mut message = Sign1Message::new(Some(claims.to_vec().unwrap()));
        sign(&mut message, alg, key)
    }

    fn verify(token: &[u8], key: &SigningKey) -> Result<Claims, String> {
        verify_cwt(token, &[key.verifying_key()], NOW).map_err(|err| err.to_string())
    }

    #[test]
    fn accepts_both_ed25519_algorithm_names_tagged_or_not() {
        let (key, other) = (signing_key(1), signing_key(2));
        for alg in [iana::AlgorithmEdDSA, iana::AlgorithmEd25519] {
            let claims = Claims {
                subject: Some("caller".into()),
                ..Default::default()
            };
            let token = token(claims, alg, &key);
            assert_eq!(token[0], 0xd2, "cose2 writes the COSE_Sign1 tag");
            for token in [&token[..], &token[1..]] {
                let trusted = [other.verifying_key(), key.verifying_key()];
                let claims = verify_cwt(token, &trusted, NOW).unwrap();
                assert_eq!(claims.subject.as_deref(), Some("caller"));
            }
        }
    }

    #[test]
    fn rejects_untrusted_keys_other_algorithms_tampering_and_critical_headers() {
        let key = signing_key(1);
        let valid = token(Claims::default(), iana::AlgorithmEdDSA, &key);
        assert!(verify(&valid, &key).is_ok());
        assert!(verify_cwt(&valid, &[], NOW).is_err());
        assert_eq!(
            verify(&valid, &signing_key(2)).unwrap_err(),
            "ed25519 signature verification failed"
        );

        let mut tampered = valid.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(verify(&tampered, &key).is_err());
        assert!(verify(b"not cbor", &key).is_err());

        let es256 = token(Claims::default(), iana::AlgorithmES256, &key);
        assert!(
            verify(&es256, &key)
                .unwrap_err()
                .starts_with("unsupported algorithm")
        );

        let label = Label::Int(1000);
        let mut critical = Sign1Message::new(Some(Claims::default().to_vec().unwrap()));
        critical.protected.set_crit(vec![label.clone()]);
        critical.protected.insert(label, true);
        let critical = sign(&mut critical, iana::AlgorithmEdDSA, &key);
        assert!(
            verify(&critical, &key)
                .unwrap_err()
                .starts_with("invalid COSE sign1 token")
        );
    }

    #[test]
    fn enforces_the_validity_window_with_five_minutes_of_skew() {
        let key = signing_key(1);
        let verify = |claims| verify(&token(claims, iana::AlgorithmEdDSA, &key), &key);
        let expires = |at: u64| Claims {
            expiration: Some(at.into()),
            ..Default::default()
        };
        let starts = |at: u64| Claims {
            not_before: Some(at.into()),
            ..Default::default()
        };

        assert!(verify(Claims::default()).is_ok());
        assert!(verify(expires(NOW - 299)).is_ok());
        assert_eq!(verify(expires(NOW - 300)).unwrap_err(), "token expired");
        assert!(verify(starts(NOW + 300)).is_ok());
        assert_eq!(
            verify(starts(NOW + 301)).unwrap_err(),
            "token not yet valid"
        );
    }
}
