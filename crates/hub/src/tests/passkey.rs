//! Passkeys from adding one to logging in with it, with a real P-256 key.
use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{rand::SystemRandom, signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING}};
use sha2::{Digest, Sha256};

const CRED: &[u8] = b"credential-1";

fn auth_data(flags: u8, count: u32, cred: Option<&[u8]>) -> Vec<u8> {
    let mut d = Sha256::digest(b"temuku.test").to_vec();
    d.push(flags);
    d.extend(count.to_be_bytes());
    if let Some(c) = cred {
        d.extend([0u8; 16]);
        d.extend((c.len() as u16).to_be_bytes());
        d.extend(c);
        d.push(0xa0);
    }
    d
}

fn client(kind: &str, challenge: &str, origin: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({ "type": kind, "challenge": challenge, "origin": origin })).unwrap()
}

async fn challenge(hub: &Hub, path: &str) -> String {
    hub.json("POST", path, Value::Null).await["challenge"].as_str().unwrap().to_owned()
}

fn assertion(key: &EcdsaKeyPair, challenge: &str, origin: &str, count: u32) -> Value {
    let (data, client) = (auth_data(0x05, count, None), client("webauthn.get", challenge, origin));
    let signed = [&data[..], &Sha256::digest(&client)[..]].concat();
    let sig = key.sign(&SystemRandom::new(), &signed).unwrap();
    json!({ "id": B64.encode(CRED), "client_data": B64.encode(client), "authenticator_data": B64.encode(data), "signature": B64.encode(sig.as_ref()) })
}

#[tokio::test]
async fn a_passkey_logs_in_once_per_challenge_and_goes_with_a_reset() {
    let mut hub = Hub::fresh();
    hub.keep_cookie(&hub.call("POST", "/api/setup", json!({ "code": hub.setup_code(), "username": "admin", "password": PASSWORD })).await);
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let spki = [&crate::passkey::P256_SPKI[..], key.public_key().as_ref()].concat();

    let c = challenge(&hub, "/api/passkeys/challenge").await;
    let add = |client: Vec<u8>, flags: u8| {
        json!({ "name": " Laptop ", "id": B64.encode(CRED), "client_data": B64.encode(client),
                "authenticator_data": B64.encode(auth_data(flags, 0, Some(CRED))), "public_key": B64.encode(&spki), "alg": -7 })
    };
    let unverified = hub.call("POST", "/api/passkeys", add(client("webauthn.create", &c, "https://temuku.test"), 0x41)).await;
    assert_eq!(code(unverified).await, "invalid_passkey", "the device did not check who holds it");
    let elsewhere = hub.call("POST", "/api/passkeys", add(client("webauthn.create", &c, "https://evil.test"), 0x45)).await;
    assert_eq!(code(elsewhere).await, "invalid_passkey");
    assert_eq!(hub.call("POST", "/api/passkeys", add(client("webauthn.create", &c, "https://temuku.test"), 0x45)).await.status(), 201);
    let listed = hub.json("GET", "/api/passkeys", Value::Null).await;
    assert_eq!((listed[0]["name"].as_str(), listed.as_array().unwrap().len()), (Some("Laptop"), 1));
    let again = hub.call("POST", "/api/passkeys", add(client("webauthn.create", &c, "https://temuku.test"), 0x45)).await;
    assert_eq!(code(again).await, "passkey_exists");

    // A challenge made for adding a passkey does not log in.
    assert_eq!(code(hub.call("POST", "/api/passkey/login", assertion(&key, &c, "https://temuku.test", 0)).await).await, "invalid_passkey");
    assert_eq!(hub.call("POST", "/api/logout", Value::Null).await.status(), 204);
    let c = challenge(&hub, "/api/passkey/challenge").await;
    assert_eq!(code(hub.call("POST", "/api/passkey/login", assertion(&key, &c, "https://evil.test", 0)).await).await, "invalid_passkey");
    let right = assertion(&key, &c, "https://temuku.test", 0);
    let login = hub.call("POST", "/api/passkey/login", right.clone()).await;
    assert_eq!(login.status(), 204);
    hub.keep_cookie(&login);
    assert_eq!(hub.call("GET", "/api/servers", Value::Null).await.status(), 200);
    assert_eq!(code(hub.call("POST", "/api/passkey/login", right).await).await, "invalid_passkey", "used twice");

    let other = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap().as_ref(), &rng).unwrap();
    let c = challenge(&hub, "/api/passkey/challenge").await;
    assert_eq!(code(hub.call("POST", "/api/passkey/login", assertion(&other, &c, "https://temuku.test", 0)).await).await, "invalid_passkey", "another key");

    auth::reset_password(&mut hub.app.conn(), None, "another password").unwrap();
    let c = challenge(&hub, "/api/passkey/challenge").await;
    assert_eq!(code(hub.call("POST", "/api/passkey/login", assertion(&key, &c, "https://temuku.test", 0)).await).await, "invalid_passkey", "a reset removes passkeys");
}
