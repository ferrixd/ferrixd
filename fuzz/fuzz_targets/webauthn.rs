#![no_main]
//! Fuzz target for passkeys: the attestation of a new one (CBOR, the
//! authenticator's data, a COSE key) and the assertion of a login. The part
//! the browser vouches for is right, so that the rest is reached.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ferrixd::passkey::{
    Assertion, Challenge, Credential, RelyingParty, b64url, decode_list, encode_list,
    verify_assertion, verify_registration,
};
use libfuzzer_sys::fuzz_target;

fn client_data(kind: &str, challenge: &Challenge) -> Vec<u8> {
    format!(
        r#"{{"type":"{kind}","challenge":"{}","origin":"https://a.test"}}"#,
        challenge.b64()
    )
    .into_bytes()
}

fuzz_target!(|data: &[u8]| {
    let rp = RelyingParty {
        id: "a.test".to_owned(),
        name: "Test".to_owned(),
        origins: vec!["https://a.test".to_owned()],
        require_uv: false,
    };
    let challenge = Challenge {
        bytes: [7; 32],
        expires_ms: u64::MAX,
    };
    let created = client_data("webauthn.create", &challenge);
    if let Ok(credential) = verify_registration(&rp, &challenge, &created, data, 0) {
        // What is stored can be read back.
        let list = [credential];
        assert_eq!(decode_list(&encode_list(&list)), list);
    }

    let _ = Assertion::parse(data).map(|a| a.credential_id());
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = Credential::decode(text);
        let _ = b64url(text);
    }
    // No signature is right for a key of zeros.
    let assertion = Assertion {
        id: String::new(),
        client_data_json: URL_SAFE_NO_PAD.encode(client_data("webauthn.get", &challenge)),
        authenticator_data: URL_SAFE_NO_PAD.encode(data),
        signature: URL_SAFE_NO_PAD.encode(data),
        user_handle: None,
    };
    for alg in [-7, -8, -257] {
        let credential = Credential {
            id: Vec::new(),
            alg,
            public_key: vec![0; 65],
            sign_count: 0,
            name: String::new(),
            created_ms: 0,
            last_used_ms: 0,
            synced: false,
        };
        assert!(verify_assertion(&rp, &challenge, &credential, &assertion, 0).is_err());
    }
});
