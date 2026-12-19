// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Persist the server identity separately from the key copied to clients.

use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use wtransport::Identity;
use wtransport::tls::client::ServerHashVerification;
use wtransport::tls::rustls::client::danger::ServerCertVerifier;
use wtransport::tls::rustls::pki_types::{
    CertificateDer, PrivatePkcs8KeyDer, UnixTime, pem::PemObject,
};
use wtransport::tls::rustls::{self, CertificateError, sign::CertifiedKey};
use wtransport::tls::{Certificate, CertificateChain, PrivateKey};

use crate::{Code, Error, Result};

const FILE: &str = "lan-identity.pem";
const LIMIT: u64 = 16 * 1024;

fn invalid() -> Error {
    Error::new(
        Code::IdentityKey,
        "Check the collector clock and private lan-identity.pem (mode 0600). Move it aside to generate a new pin.",
    )
}

// Use the same verifier as remote clients. Only expiry allows automatic
// replacement. A corrupt file or a clock going backwards must fail visibly.
fn restore(bytes: &[u8], now: UnixTime) -> Result<Option<Identity>> {
    let cert = CertificateDer::from_pem_slice(bytes).map_err(|_| invalid())?;
    let key = PrivatePkcs8KeyDer::from_pem_slice(bytes).map_err(|_| invalid())?;
    // The WebTransport config builder assumes a valid, matching key pair.
    let signing = rustls::crypto::ring::sign::any_ecdsa_type(&key.clone_key().into())
        .map_err(|_| invalid())?;
    CertifiedKey::new(vec![cert.clone()], signing)
        .keys_match()
        .map_err(|_| invalid())?;
    let leaf = Certificate::from_der(cert.to_vec()).map_err(|_| invalid())?;
    let verifier = ServerHashVerification::new([leaf.hash()]);
    let name = "localhost".try_into().expect("static DNS name");
    match verifier.verify_server_cert(&cert, &[], &name, &[], now) {
        Ok(_) => Ok(Some(Identity::new(
            CertificateChain::single(leaf),
            PrivateKey::from_der_pkcs8(key.secret_pkcs8_der().to_vec()),
        ))),
        Err(rustls::Error::InvalidCertificate(CertificateError::Expired)) => Ok(None),
        Err(_) => Err(invalid()),
    }
}

fn encode(tls: &Identity) -> String {
    format!(
        "{}\n{}",
        tls.certificate_chain().as_slice()[0].to_pem(),
        tls.private_key().to_secret_pem()
    )
}

// Called under the same exclusive collector lock as lan.key creation.
pub(super) fn load_or_create(home: &Path) -> Result<Identity> {
    let path = home.join(FILE);
    match path.symlink_metadata() {
        Ok(meta) => {
            if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 || meta.len() > LIMIT {
                return Err(invalid());
            }
            let mut bytes = Vec::new();
            fs::File::open(path)?.take(LIMIT).read_to_end(&mut bytes)?;
            if let Some(tls) = restore(&bytes, UnixTime::now())? {
                return Ok(tls);
            }
            eprintln!(
                "Collector certificate expired. Verify the new BIRDSONG_PIN on paired devices."
            );
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let tls = Identity::self_signed(["localhost"])
        .map_err(|_| Error::invalid("Cannot create collector certificate"))?;
    crate::identity::Identity::write_private(home, FILE, encode(&tls).as_bytes())?;
    Ok(tls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn only_expired_matching_credentials_can_be_rotated() {
        let tls = Identity::self_signed(["localhost"]).unwrap();
        let bytes = encode(&tls);
        let now = UnixTime::now();
        let restored = restore(bytes.as_bytes(), now).unwrap().unwrap();
        assert_eq!(
            restored.certificate_chain().as_slice()[0].hash(),
            tls.certificate_chain().as_slice()[0].hash()
        );
        let later = UnixTime::since_unix_epoch(Duration::from_secs(now.as_secs() + 15 * 86400));
        assert!(restore(bytes.as_bytes(), later).unwrap().is_none());
        let other = Identity::self_signed(["localhost"]).unwrap();
        let mixed = format!(
            "{}\n{}",
            tls.certificate_chain().as_slice()[0].to_pem(),
            other.private_key().to_secret_pem()
        );
        assert!(restore(mixed.as_bytes(), later).is_err());
        assert!(restore(b"invalid", now).is_err());
    }
}
