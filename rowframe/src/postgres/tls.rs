use std::sync::Arc;

use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use rustls::{ClientConfig, RootCertStore};
use sha2::{Digest, Sha224, Sha256, Sha384, Sha512};
use x509_parser::asn1_rs::oid;
use x509_parser::oid_registry::{
    OID_HASH_SHA1, OID_MD5_WITH_RSA, OID_NIST_HASH_SHA256, OID_NIST_HASH_SHA384,
    OID_NIST_HASH_SHA512, OID_PKCS1_MD5WITHRSAENC, OID_PKCS1_RSASSAPSS, OID_PKCS1_SHA1WITHRSA,
    OID_PKCS1_SHA224WITHRSA, OID_PKCS1_SHA256WITHRSA, OID_PKCS1_SHA384WITHRSA,
    OID_PKCS1_SHA512WITHRSA, OID_SHA1_WITH_RSA, OID_SIG_DSA_WITH_SHA1, OID_SIG_ECDSA_WITH_SHA224,
    OID_SIG_ECDSA_WITH_SHA256, OID_SIG_ECDSA_WITH_SHA384, OID_SIG_ECDSA_WITH_SHA512,
};
use x509_parser::signature_algorithm::RsaSsaPssParams;
use x509_parser::x509::AlgorithmIdentifier;

use super::PostgresError;
use crate::Error;

/// Reusable TLS configuration for PostgreSQL connections.
#[derive(Clone, Debug)]
pub struct PostgresTlsConfig(Arc<ClientConfig>);

impl PostgresTlsConfig {
    /// Trust the PEM-encoded CA certificates in a bundle, such as an Amazon RDS CA bundle.
    ///
    /// The server must present a trusted certificate valid for the supplied server name.
    /// An empty bundle or an invalid certificate returns an error.
    /// This selects the AWS-LC provider for this client only. To supply a
    /// different provider, use [`Self::from_rustls`].
    pub fn from_pem(pem: &[u8]) -> Result<Self, Error> {
        let mut roots = RootCertStore::empty();
        for certificate in CertificateDer::pem_slice_iter(pem) {
            let certificate = certificate
                .map_err(|_| PostgresError::TlsConfiguration("malformed PostgreSQL CA bundle"))?;
            roots.add(certificate).map_err(PostgresError::Tls)?;
        }
        if roots.is_empty() {
            return Err(PostgresError::TlsConfiguration(
                "PostgreSQL CA bundle contains no certificates",
            )
            .into());
        }

        let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(PostgresError::Tls)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self(Arc::new(config)))
    }

    /// Use a caller-configured rustls client, for example with private CA roots or client auth.
    ///
    /// Certificate verification follows the supplied configuration.
    pub fn from_rustls(config: Arc<ClientConfig>) -> Self {
        Self(config)
    }

    pub(super) fn rustls(&self) -> Arc<ClientConfig> {
        Arc::clone(&self.0)
    }
}

// PostgreSQL SSLRequest: length (8), request code (80877103).
pub(super) const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];

pub(super) fn check_ssl_response(reply: u8) -> Result<(), Error> {
    match reply {
        b'S' => Ok(()),
        b'N' => Err(Error::Unsupported("PostgreSQL server declined TLS")),
        _ => Err(Error::Protocol("unexpected PostgreSQL SSLRequest response")),
    }
}

pub(super) fn server_name(name: &str) -> Result<ServerName<'static>, Error> {
    ServerName::try_from(name)
        .map(|name| name.to_owned())
        .map_err(|_| Error::InvalidInput("invalid PostgreSQL TLS server name"))
}

pub(super) fn channel_binding(cert: Option<&CertificateDer<'_>>) -> Option<Vec<u8>> {
    let der = cert?.as_ref();
    let (_, cert) = x509_parser::parse_x509_certificate(der).ok()?;
    let hash = match certificate_hash(&cert.signature_algorithm)? {
        CertificateHash::Sha224 => Sha224::digest(der).to_vec(),
        CertificateHash::Sha256 => Sha256::digest(der).to_vec(),
        CertificateHash::Sha384 => Sha384::digest(der).to_vec(),
        CertificateHash::Sha512 => Sha512::digest(der).to_vec(),
    };
    Some(hash)
}

enum CertificateHash {
    Sha224,
    Sha256,
    Sha384,
    Sha512,
}

fn certificate_hash(signature: &AlgorithmIdentifier<'_>) -> Option<CertificateHash> {
    use CertificateHash::*;

    // RFC 5929 §4.1 substitutes SHA-256 for MD5 and SHA-1. A signature with
    // no selected hash (e.g. pure EdDSA) has no tls-server-end-point binding.
    match &signature.algorithm {
        oid if oid == &OID_PKCS1_RSASSAPSS => rsa_pss_hash(signature),
        oid if [
            OID_PKCS1_MD5WITHRSAENC,
            OID_MD5_WITH_RSA,
            OID_PKCS1_SHA1WITHRSA,
            OID_SHA1_WITH_RSA,
            OID_SIG_DSA_WITH_SHA1,
            oid!(1.2.840.10045.4.1), // ecdsa-with-SHA1
            OID_PKCS1_SHA256WITHRSA,
            OID_SIG_ECDSA_WITH_SHA256,
        ]
        .contains(oid) =>
        {
            Some(Sha256)
        }
        oid if oid == &OID_PKCS1_SHA224WITHRSA || oid == &OID_SIG_ECDSA_WITH_SHA224 => Some(Sha224),
        oid if oid == &OID_PKCS1_SHA384WITHRSA || oid == &OID_SIG_ECDSA_WITH_SHA384 => Some(Sha384),
        oid if oid == &OID_PKCS1_SHA512WITHRSA || oid == &OID_SIG_ECDSA_WITH_SHA512 => Some(Sha512),
        _ => None,
    }
}

fn rsa_pss_hash(signature: &AlgorithmIdentifier<'_>) -> Option<CertificateHash> {
    use CertificateHash::*;

    let params = RsaSsaPssParams::try_from(signature.parameters()?).ok()?;
    let hash = params.hash_algorithm_oid();
    let mask = params.mask_gen_algorithm().ok()?;
    // RFC 5929 leaves the binding undefined if the signature uses multiple hashes.
    if mask.mgf != oid!(1.2.840.113549.1.1.8) || &mask.hash != hash {
        return None;
    }
    match hash {
        oid if oid == &OID_HASH_SHA1 || oid == &OID_NIST_HASH_SHA256 => Some(Sha256),
        oid if oid == &oid!(2.16.840.1.101.3.4.2.4) => Some(Sha224),
        oid if oid == &OID_NIST_HASH_SHA384 => Some(Sha384),
        oid if oid == &OID_NIST_HASH_SHA512 => Some(Sha512),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_or_malformed_ca_bundles() {
        let missing = PostgresTlsConfig::from_pem(b"");
        assert!(matches!(
            missing,
            Err(Error::Postgres(PostgresError::TlsConfiguration(
                "PostgreSQL CA bundle contains no certificates"
            )))
        ));

        let malformed = PostgresTlsConfig::from_pem(b"-----BEGIN CERTIFICATE-----\n");
        assert!(matches!(
            malformed,
            Err(Error::Postgres(PostgresError::TlsConfiguration(
                "malformed PostgreSQL CA bundle"
            )))
        ));
    }

    #[test]
    fn rejects_invalid_der_even_in_well_formed_pem() {
        let invalid = PostgresTlsConfig::from_pem(
            b"-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n",
        );
        assert!(matches!(
            invalid,
            Err(Error::Postgres(PostgresError::Tls(_)))
        ));
    }
}
