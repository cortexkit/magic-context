use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use nkeys::KeyPair;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub struct Operator {
    keys: KeyPair,
    system: Account,
}

impl Operator {
    pub fn new() -> Self {
        Self {
            keys: KeyPair::new_operator(),
            system: Account::new("system", false),
        }
    }

    pub fn config(&self, root: &Path, accounts: &[Account]) -> String {
        let system = self.system.public_key();
        let operator = issue(
            &self.keys,
            &self.keys.public_key(),
            "test operator",
            json!({"type":"operator","version":2,"system_account":system}),
        );
        let path = root.join("operator.jwt");
        std::fs::write(&path, operator).unwrap();
        let preloaded = std::iter::once(&self.system)
            .chain(accounts)
            .map(|account| {
                let key = account.public_key();
                let jwt = account.claim(&self.keys);
                format!("{key}: {jwt:?}")
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("operator: {:?}\nsystem_account: {system}\nresolver: MEMORY\nresolver_preload {{\n{preloaded}\n}}", path)
    }
}

pub struct Account {
    keys: KeyPair,
    name: String,
    jetstream: bool,
}

impl Account {
    pub fn new(name: &str, jetstream: bool) -> Self {
        Self {
            keys: KeyPair::new_account(),
            name: name.into(),
            jetstream,
        }
    }

    pub fn public_key(&self) -> String {
        self.keys.public_key()
    }

    fn claim(&self, operator: &KeyPair) -> String {
        let mut limits = json!({"subs":-1,"data":-1,"payload":-1,"imports":-1,"exports":-1,"wildcards":true,"conn":-1,"leaf":-1});
        if self.jetstream {
            for name in ["mem_storage", "disk_storage", "streams", "consumer"] {
                limits[name] = json!(-1);
            }
        }
        issue(
            operator,
            &self.public_key(),
            &self.name,
            json!({"type":"account","version":2,"limits":limits,"default_permissions":{"pub":{},"sub":{}}}),
        )
    }

    pub fn credential(&self, name: &str, pub_grant: Value, sub_grant: Value) -> String {
        let user = KeyPair::new_user();
        let token = issue(
            &self.keys,
            &user.public_key(),
            name,
            json!({"type":"user","version":2,"pub":pub_grant,"sub":sub_grant,"subs":-1,"data":-1,"payload":-1}),
        );
        let seed = user.seed().unwrap();
        format!("-----BEGIN NATS USER JWT-----\n{token}\n------END NATS USER JWT------\n\n-----BEGIN USER NKEY SEED-----\n{seed}\n------END USER NKEY SEED------\n")
    }
}

fn issue(signer: &KeyPair, subject: &str, name: &str, nats: Value) -> String {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = json!({"jti":"", "iat":time, "iss":signer.public_key(), "sub":subject, "name":name, "nats":nats});
    // The test servers authenticate these grants exactly like production
    // leaf JWTs. Signing uses disposable keys, never a live credential.
    claims["jti"] = json!(format!("{:X}", Sha256::digest(claims.to_string())));
    let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ed25519-nkey"}"#);
    let data = URL_SAFE_NO_PAD.encode(claims.to_string());
    let body = format!("{header}.{data}");
    let signature = signer.sign(body.as_bytes()).unwrap();
    format!("{body}.{}", URL_SAFE_NO_PAD.encode(signature))
}
