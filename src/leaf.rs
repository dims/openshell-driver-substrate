// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The client certificate of the relay in an agent. The agent makes the key
//! of its TLS client and names the public half in its question. The driver
//! signs a certificate for that key with the CA of the agents, which the
//! front of the supervisor pool trusts for a client. The front then asks the
//! driver about the certificate that a connection shows. A certificate ends
//! when the CA ends, so the driver signs none with a CA that ends soon.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair,
    KeyUsagePurpose, PublicKeyData, SerialNumber, SubjectPublicKeyInfo,
};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, UtcOffset};
use tokio_rustls::rustls::RootCertStore;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, UnixTime};
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use wire::SecretKey;
use x509_parser::extensions::{ParsedExtension, X509Extension};
use x509_parser::oid_registry::{OID_X509_EXT_BASIC_CONSTRAINTS, OID_X509_EXT_KEY_USAGE, Oid};

/// The DER SubjectPublicKeyInfo of an ECDSA P-256 key, before the point:
/// the two algorithm identifiers and the head of the bit string.
const P256_SPKI_HEAD: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];
/// The head, the mark of an uncompressed point, and its two coordinates.
const P256_SPKI_LEN: usize = P256_SPKI_HEAD.len() + 1 + 64;

/// A certificate is valid from this long before the driver signs it: the
/// clock of the front can be behind.
const BEFORE: Duration = Duration::from_secs(5 * 60);
/// The driver signs only with a CA that is valid for this long from now. A
/// boot dials the front with its certificate, and the certificate ends when
/// the CA ends.
const MARGIN: Duration = Duration::from_secs(24 * 60 * 60);

/// The first second of the certificate that the load signs as a proof:
/// 2000-01-01T00:00:00Z. The certificate is valid for [`PROOF_LENGTH`], and
/// the load checks it in the middle of that time, so the clock and the
/// dates of the CA are no reason to refuse a CA.
const PROOF_START: Duration = Duration::from_secs(946_684_800);
const PROOF_LENGTH: Duration = Duration::from_secs(24 * 60 * 60);

/// What the driver says of a key file that it cannot read. The text of the
/// parser is not in it: that text can have lines of the key.
const NO_KEY: &str = "the key: it is not PEM, it is not a private key that the driver can read, \
     or its first block is not the key (a file of `openssl ecparam -genkey` starts with an \
     EC PARAMETERS block)";

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Random bytes, from the random source of the wire crate.
pub(crate) fn random<const N: usize>() -> [u8; N] {
    let digits = SecretKey::generate().hex();
    let mut bytes = [0; N];
    for (byte, pair) in bytes.iter_mut().zip(digits.as_bytes().chunks(2)) {
        let pair = std::str::from_utf8(pair).expect("hexadecimal digits are ASCII");
        *byte = u8::from_str_radix(pair, 16).expect("two hexadecimal digits are a byte");
    }
    bytes
}

/// `time` as a date of a certificate, which has whole seconds.
fn date(time: SystemTime) -> Result<OffsetDateTime, String> {
    let seconds = time.duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?;
    let seconds = i64::try_from(seconds.as_secs()).map_err(|e| e.to_string())?;
    OffsetDateTime::from_unix_timestamp(seconds).map_err(|e| e.to_string())
}

/// The key of the TLS client of an agent: the DER SubjectPublicKeyInfo that
/// [`spki_der`] took.
pub struct ClientKey(Vec<u8>);

impl ClientKey {
    /// The `tls_spki` of the key: the 182 lower-case hexadecimal digits of
    /// its DER.
    pub fn tls_spki(&self) -> String {
        hex(&self.0)
    }
}

/// Why [`spki_der`] gives no key.
#[derive(Debug, PartialEq, Eq)]
pub enum KeyError {
    /// The key is refused, with the reason.
    Refused(&'static str),
    /// The driver could not check the key.
    Unchecked,
}

/// The key that `tls_spki` of a question names: 182 lower-case hexadecimal
/// digits of the SubjectPublicKeyInfo of an uncompressed ECDSA P-256 key,
/// and nothing else. The key is a point of the curve.
pub fn spki_der(tls_spki: &str) -> Result<ClientKey, KeyError> {
    const REFUSED: &str =
        "the key of the TLS client is not the SubjectPublicKeyInfo of a P-256 key";
    let digits = tls_spki.as_bytes();
    let digit = |byte: &u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte);
    if digits.len() != 2 * P256_SPKI_LEN || !digits.iter().all(digit) {
        return Err(KeyError::Refused(REFUSED));
    }
    let der: Vec<u8> = digits
        .chunks(2)
        .map(|pair| {
            let pair = std::str::from_utf8(pair).expect("hexadecimal digits are ASCII");
            u8::from_str_radix(pair, 16).expect("two hexadecimal digits are a byte")
        })
        .collect();
    if der[..P256_SPKI_HEAD.len()] != P256_SPKI_HEAD || der[P256_SPKI_HEAD.len()] != 0x04 {
        return Err(KeyError::Refused(REFUSED));
    }
    let point = &der[P256_SPKI_HEAD.len()..];
    let own = aws_lc_rs::kx_group::SECP256R1.start();
    on_curve(own.map(|own| own.complete(point)))?;
    Ok(ClientKey(der))
}

/// What a key agreement with the point of a key says of the key. The outer
/// result is the start of the agreement, for which the driver makes a key
/// of its own from random bytes. The inner one is the end of the agreement,
/// which fails when the point is not on the curve.
fn on_curve<T, E>(agreement: Result<Result<T, E>, E>) -> Result<(), KeyError> {
    match agreement {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(_)) => Err(KeyError::Refused("the key is not a point of P-256")),
        Err(_) => Err(KeyError::Unchecked),
    }
}

/// A client certificate of an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leaf {
    pub pem: String,
    /// SHA-256 of the DER certificate, in hexadecimal digits. The front
    /// names the certificate of a connection with it.
    pub sha256: String,
}

/// The CA of the agents.
pub struct Issuer {
    issuer: rcgen::Issuer<'static, KeyPair>,
    /// The end of the certificate of the CA.
    not_after: OffsetDateTime,
    /// The time of each check and each signature.
    now: Box<dyn Fn() -> SystemTime + Send + Sync>,
}

impl Issuer {
    /// From the certificate of the CA and its key, both in PEM. The key is
    /// the one of the certificate, and the certificate is one of a CA that
    /// can sign a certificate. As a proof, the CA signs one certificate, and
    /// that certificate passes the check that the front makes of a TLS
    /// client certificate: the chain to this CA, the name constraints of
    /// the CA, and the use of a client. The front refuses each certificate
    /// of a CA whose name has one attribute type more than once, because
    /// the name of the issuer in a certificate that the driver signs has
    /// that type one time. It also refuses each certificate of a CA with a
    /// directoryName name constraint. The proof has dates of its own, so
    /// the clock and the dates of the CA are no reason to refuse a CA here:
    /// [`Issuer::check`] reads them.
    pub fn new(certificate: &str, key: &str) -> Result<Self, String> {
        Self::new_with_clock(certificate, key, SystemTime::now)
    }

    /// [`Issuer::new`] with `now` as the clock of each check and each
    /// signature, in the place of the clock of the system.
    pub(crate) fn new_with_clock(
        certificate: &str,
        key: &str,
        now: impl Fn() -> SystemTime + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let key = KeyPair::from_pem(key).map_err(|_| NO_KEY.to_string())?;
        let certificate = CertificateDer::from_pem_slice(certificate.as_bytes())
            .map_err(|e| format!("the certificate: {e}"))?;
        let (_, parsed) = x509_parser::parse_x509_certificate(&certificate)
            .map_err(|e| format!("the certificate: {e}"))?;
        // The front refuses a leaf of another key, and its error has no cause.
        if key.subject_public_key_info() != parsed.public_key().raw {
            return Err("the key: it is not the key of the certificate".to_string());
        }
        let extension = |oid: &Oid<'static>| {
            parsed
                .get_extension_unique(oid)
                .map(|found| found.map(X509Extension::parsed_extension))
                .map_err(|e| format!("the certificate: {e}"))
        };
        match extension(&OID_X509_EXT_BASIC_CONSTRAINTS)? {
            Some(ParsedExtension::BasicConstraints(constraints)) if constraints.ca => {}
            Some(ParsedExtension::BasicConstraints(_)) | None => {
                return Err("the certificate: it is not the certificate of a CA".to_string());
            }
            Some(_) => {
                return Err("the certificate: its basic constraints do not parse".to_string());
            }
        }
        match extension(&OID_X509_EXT_KEY_USAGE)? {
            // A CA with no key usage can sign a certificate.
            None => {}
            Some(ParsedExtension::KeyUsage(usage)) if usage.key_cert_sign() => {}
            Some(ParsedExtension::KeyUsage(_)) => {
                return Err("the certificate: its key usage has no keyCertSign".to_string());
            }
            Some(_) => return Err("the certificate: its key usage does not parse".to_string()),
        }
        let not_after = parsed.validity().not_after.to_datetime();
        let issuer = rcgen::Issuer::from_ca_cert_der(&certificate, key)
            .map_err(|e| format!("the certificate: {e}"))?;
        let issuer = Self {
            issuer,
            not_after,
            now: Box::new(now),
        };
        issuer.prove(certificate).map_err(|e| {
            format!(
                "the certificate: a certificate that it signs does not pass the check of a \
                 TLS client certificate: {e}"
            )
        })?;
        Ok(issuer)
    }

    /// The CA signs a certificate for a new key, and that certificate passes
    /// the check that the front makes of a TLS client certificate, with the
    /// certificate `ca` of the CA as the root.
    fn prove(&self, ca: CertificateDer<'static>) -> Result<(), String> {
        let key =
            KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
        let key = ClientKey(key.subject_public_key_info());
        let start = UNIX_EPOCH + PROOF_START;
        let leaf = self.issue(&key, date(start)?, date(start + PROOF_LENGTH)?)?;
        let mut roots = RootCertStore::empty();
        roots.add(ca).map_err(|e| e.to_string())?;
        let provider = Arc::new(aws_lc_rs::default_provider());
        let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .map_err(|e| e.to_string())?;
        let middle = UnixTime::since_unix_epoch(PROOF_START + PROOF_LENGTH / 2);
        verifier
            .verify_client_cert(leaf.der(), &[], middle)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// An error when the CA ends in less than [`MARGIN`] from now. The dates
    /// of a certificate have whole seconds, and the check has that precision.
    pub fn check(&self) -> Result<(), String> {
        self.check_at((self.now)())
    }

    fn check_at(&self, now: SystemTime) -> Result<(), String> {
        if date(now + MARGIN)? <= self.not_after {
            return Ok(());
        }
        let end = self.not_after.to_offset(UtcOffset::UTC);
        Err(format!(
            "the certificate of the CA is valid until {:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z, \
             and that is less than {} h from now",
            end.year(),
            u8::from(end.month()),
            end.day(),
            end.hour(),
            end.minute(),
            end.second(),
            MARGIN.as_secs() / 3600
        ))
    }

    /// A client certificate for the key. It ends when the CA ends. A CA
    /// that ends in less than [`MARGIN`] signs nothing.
    pub fn sign(&self, key: &ClientKey) -> Result<Leaf, String> {
        self.sign_at(key, (self.now)())
    }

    fn sign_at(&self, key: &ClientKey, now: SystemTime) -> Result<Leaf, String> {
        self.check_at(now)?;
        let certificate = self.issue(key, date(now - BEFORE)?, self.not_after)?;
        Ok(Leaf {
            pem: certificate.pem(),
            sha256: hex(&Sha256::digest(certificate.der())),
        })
    }

    /// A client certificate of the CA for the key, with these dates.
    fn issue(
        &self,
        key: &ClientKey,
        not_before: OffsetDateTime,
        not_after: OffsetDateTime,
    ) -> Result<rcgen::Certificate, String> {
        let key = SubjectPublicKeyInfo::from_der(&key.0).map_err(|e| e.to_string())?;
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, "openshell-substrate-agent");
        params.not_before = not_before;
        params.not_after = not_after;
        let mut serial: [u8; 16] = random();
        // A positive number of 16 bytes.
        serial[0] = (serial[0] & 0x7f) | 0x40;
        params.serial_number = Some(SerialNumber::from_slice(&serial));
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params.use_authority_key_identifier_extension = true;
        params
            .signed_by(&key, &self.issuer)
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use rcgen::{
        BasicConstraints, CustomExtension, GeneralSubtree, IsCa, NameConstraints, RsaKeySize,
        SigningKey,
    };

    use super::*;

    const SECOND: Duration = Duration::from_secs(1);
    const HOUR: Duration = Duration::from_secs(60 * 60);
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    /// The end of the CA of a test with a clock of its own.
    const END: Duration = Duration::from_secs(1_900_000_000);
    const END_TEXT: &str = "2030-03-17T17:46:40Z";

    fn end() -> SystemTime {
        UNIX_EPOCH + END
    }

    /// What the driver says of a CA that ends at `end` in less than a day.
    fn refusal(end: &str) -> String {
        format!(
            "the certificate of the CA is valid until {end}, and that is less than 24 h from now"
        )
    }

    fn ca_params(name: &str) -> CertificateParams {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params
    }

    /// A name of these attributes.
    fn name(attributes: &[(DnType, &str)]) -> DistinguishedName {
        let mut name = DistinguishedName::new();
        for (kind, value) in attributes {
            name.push(kind.clone(), *value);
        }
        name
    }

    /// The certificate of `params`, which the key signs for itself, and the
    /// key, in PEM.
    fn signed_with(params: CertificateParams, key: &KeyPair) -> (String, String) {
        (params.self_signed(key).unwrap().pem(), key.serialize_pem())
    }

    /// As `signed_with`, with a new P-384 key.
    fn signed(params: CertificateParams) -> (String, String) {
        signed_with(params, &KeyPair::generate().unwrap())
    }

    /// A PEM block of the label for the DER, in lines of 64 characters.
    fn pem(label: &str, der: &[u8]) -> String {
        const DIGITS: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut text = format!("-----BEGIN {label}-----\n");
        for (group, bytes) in der.chunks(3).enumerate() {
            let mut three = [0; 3];
            three[..bytes.len()].copy_from_slice(bytes);
            let bits = u32::from_be_bytes([0, three[0], three[1], three[2]]);
            for digit in 0..4 {
                let index = (bits >> (18 - 6 * digit)) & 63;
                text.push(if digit <= bytes.len() {
                    char::from(DIGITS[index as usize])
                } else {
                    '='
                });
            }
            if group % 16 == 15 {
                text.push('\n');
            }
        }
        format!("{}\n-----END {label}-----\n", text.trim_end())
    }

    /// The SEC1 key file of a P-256 key, as `openssl ecparam -genkey` writes
    /// it after the parameters: the key, the curve and the point.
    fn sec1(key: &KeyPair) -> String {
        // In the PKCS#8 that rcgen writes, the key is at these bytes, and
        // the point is the end.
        let pkcs8 = key.serialize_der();
        let mut der = vec![0x30, 0x77, 0x02, 0x01, 0x01, 0x04, 0x20];
        der.extend(&pkcs8[36..68]);
        der.extend([
            0xa0, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
        ]);
        der.extend([0xa1, 0x44, 0x03, 0x42, 0x00]);
        der.extend(&pkcs8[pkcs8.len() - 65..]);
        pem("EC PRIVATE KEY", &der)
    }

    /// The CA of `params` with an Ed25519 key, where each `stand_in` of the
    /// names is the attribute type `oid` (both in DER): rcgen writes one
    /// attribute of a type in a name. The key signs the result.
    fn ca_with_type(params: CertificateParams, stand_in: &[u8], oid: &[u8]) -> (String, String) {
        let key = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut der = params.self_signed(&key).unwrap().der().to_vec();
        let (_, parsed) = x509_parser::parse_x509_certificate(&der).unwrap();
        let mut signed = parsed.tbs_certificate.as_ref().to_vec();
        let start = der.windows(signed.len()).position(|bytes| bytes == signed);
        let start = start.unwrap();
        for at in 0..=signed.len() - stand_in.len() {
            if signed[at..].starts_with(stand_in) {
                signed[at..at + oid.len()].copy_from_slice(oid);
            }
        }
        der[start..start + signed.len()].copy_from_slice(&signed);
        // The signature of an Ed25519 key is the last 64 bytes.
        let signature = key.sign(&signed).unwrap();
        let end = der.len() - signature.len();
        der[end..].copy_from_slice(&signature);
        (pem("CERTIFICATE", &der), key.serialize_pem())
    }

    /// A CA of the name: its certificate and its key, in PEM. It ends in the
    /// year 4096.
    pub(crate) fn ca(name: &str) -> (String, String) {
        signed(ca_params(name))
    }

    /// The CA of the agents with a certificate that ends at `end`.
    pub(crate) fn ca_until(end: SystemTime) -> (String, String) {
        let mut params = ca_params("agents");
        params.not_after = date(end).unwrap();
        signed(params)
    }

    /// The key of a TLS client, as an agent makes it: the key in PEM and
    /// the `tls_spki` of its questions.
    pub(crate) fn client_key() -> (String, String) {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        (key.serialize_pem(), hex(&key.subject_public_key_info()))
    }

    /// The result of the check of a client certificate against `roots`, as
    /// the front and the driver make it.
    pub(crate) fn verify_client(roots: &str, leaf: &str) -> Result<(), String> {
        verify_client_at(roots, leaf, UnixTime::now())
    }

    /// As `verify_client`, at the time `at`.
    fn verify_client_at(roots: &str, leaf: &str, at: UnixTime) -> Result<(), String> {
        let mut store = RootCertStore::empty();
        for root in CertificateDer::pem_slice_iter(roots.as_bytes()) {
            store.add(root.unwrap()).unwrap();
        }
        let provider = Arc::new(aws_lc_rs::default_provider());
        let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(store), provider)
            .build()
            .unwrap();
        let leaf = CertificateDer::from_pem_slice(leaf.as_bytes()).unwrap();
        verifier
            .verify_client_cert(&leaf, &[], at)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// The first and the last second of a certificate in PEM.
    fn validity(certificate: &str) -> (i64, i64) {
        let certificate = CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap();
        let (_, parsed) = x509_parser::parse_x509_certificate(&certificate).unwrap();
        let validity = parsed.validity();
        (
            validity.not_before.timestamp(),
            validity.not_after.timestamp(),
        )
    }

    fn seconds(time: SystemTime) -> i64 {
        i64::try_from(time.duration_since(UNIX_EPOCH).unwrap().as_secs()).unwrap()
    }

    #[test]
    fn the_key_of_a_question_is_the_spki_of_a_p256_key_and_nothing_else() {
        let refused = Some(KeyError::Refused(
            "the key of the TLS client is not the SubjectPublicKeyInfo of a P-256 key",
        ));
        let (_, spki) = client_key();
        let ClientKey(der) = spki_der(&spki).unwrap();
        assert_eq!(der.len(), 91);
        assert_eq!(hex(&der), spki);
        // One other bit in each byte of the head and in the mark of the
        // point.
        for at in 0..=P256_SPKI_HEAD.len() {
            let mut other = der.clone();
            other[at] ^= 0x01;
            assert_eq!(spki_der(&hex(&other)).err(), refused, "{at}");
        }

        let other_curve = hex(&KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384)
            .unwrap()
            .subject_public_key_info());
        let ed25519 = hex(&KeyPair::generate_for(&rcgen::PKCS_ED25519)
            .unwrap()
            .subject_public_key_info());
        // A compressed point in the place of the two coordinates.
        let compressed = format!("{}02{}", &spki[..52], &spki[54..]);
        // The same key with the OID of another curve (secp256k1 has 5 bytes,
        // so the length changes: here the last byte of the OID only).
        let other_oid = format!("{}08{}", &spki[..44], &spki[46..]);
        for other in [
            "",
            &spki[2..],
            &format!("{spki}00"),
            &spki.to_uppercase(),
            &format!("{}g", &spki[1..]),
            &format!(" {}", &spki[1..]),
            &other_curve,
            &ed25519,
            &compressed,
            &other_oid,
        ] {
            assert_eq!(spki_der(other).err(), refused, "{other}");
        }
    }

    #[test]
    fn the_key_of_a_question_is_a_point_of_the_curve() {
        let ClientKey(good) = spki_der(&client_key().1).unwrap();
        let point =
            |coordinates: [u8; 64]| [&good[..=P256_SPKI_HEAD.len()], &coordinates[..]].concat();
        // A good key with one other bit in a coordinate.
        let mut near = good.clone();
        near[P256_SPKI_LEN - 1] ^= 0x01;
        for refused in [point([0x00; 64]), point([0xff; 64]), near] {
            assert_eq!(
                spki_der(&hex(&refused)).err(),
                Some(KeyError::Refused("the key is not a point of P-256"))
            );
        }
        // An agreement that did not start says nothing of the point.
        assert_eq!(on_curve::<(), ()>(Err(())), Err(KeyError::Unchecked));
    }

    #[test]
    fn a_leaf_is_a_client_certificate_of_the_ca_of_the_agents_for_the_key_of_the_question() {
        // A CA with a P-256 key and a name of more than a CN.
        let mut params = ca_params("agents");
        params.distinguished_name = name(&[
            (DnType::OrganizationName, "example"),
            (DnType::OrganizationalUnitName, "sandboxes"),
            (DnType::CommonName, "agents"),
        ]);
        let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let (ca_certificate, ca_key) = signed_with(params, &ca_key);
        let (other_ca, _) = ca("front");
        let issuer = Issuer::new(&ca_certificate, &ca_key).unwrap();
        let (_, spki) = client_key();
        let key = spki_der(&spki).unwrap();
        let leaf = issuer.sign(&key).unwrap();

        // The chain and the use: a client of this CA and of no other one.
        verify_client(&ca_certificate, &leaf.pem).unwrap();
        assert!(verify_client(&other_ca, &leaf.pem).is_err());
        let certificate = CertificateDer::from_pem_slice(leaf.pem.as_bytes()).unwrap();
        assert_eq!(leaf.sha256, hex(&Sha256::digest(&certificate)));
        assert_eq!(leaf.sha256.len(), 64);

        let (_, parsed) = x509_parser::parse_x509_certificate(&certificate).unwrap();
        // The key is the one of the question, byte for byte.
        assert_eq!(parsed.public_key().raw, key.0);
        // The name of each agent.
        assert_eq!(parsed.subject().to_string(), "CN=openshell-substrate-agent");
        // The extensions, each one with its OID, its critical mark and its
        // DER, and no other one: no basic constraints and no other name.
        let ca_der = CertificateDer::from_pem_slice(ca_certificate.as_bytes()).unwrap();
        let (_, ca_parsed) = x509_parser::parse_x509_certificate(&ca_der).unwrap();
        let key_id = ca_parsed
            .extensions()
            .iter()
            .find_map(|extension| match extension.parsed_extension() {
                ParsedExtension::SubjectKeyIdentifier(id) => Some(id.0),
                _ => None,
            })
            .unwrap();
        let authority = [&[0x30, 0x16, 0x80, 0x14], key_id].concat();
        let mut extensions: Vec<(String, bool, &[u8])> = parsed
            .extensions()
            .iter()
            .map(|extension| {
                let oid = extension.oid.to_id_string();
                (oid, extension.critical, extension.value)
            })
            .collect();
        extensions.sort();
        assert_eq!(
            extensions,
            [
                // The key usage: digitalSignature only.
                ("2.5.29.15".to_string(), true, &[0x03, 0x02, 0x07, 0x80][..]),
                // The authority key identifier: the key identifier of the CA.
                ("2.5.29.35".to_string(), false, &authority[..]),
                // The extended key usage: clientAuth only.
                (
                    "2.5.29.37".to_string(),
                    false,
                    &[
                        0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02
                    ][..]
                ),
            ]
        );
        // It is valid from five minutes before the clock of the driver to
        // the end of the CA.
        let now = seconds(SystemTime::now());
        let (from, to) = validity(&leaf.pem);
        assert!((now - 310..=now - 290).contains(&from), "{from} {now}");
        assert_eq!(to, validity(&ca_certificate).1);
    }

    #[test]
    fn the_serial_number_of_a_leaf_is_a_positive_number_of_16_random_bytes() {
        let (certificate, key) = ca("agents");
        let issuer = Issuer::new(&certificate, &key).unwrap();
        let key = spki_der(&client_key().1).unwrap();
        let serials: Vec<Vec<u8>> = (0..32)
            .map(|_| {
                let leaf = issuer.sign(&key).unwrap();
                let der = CertificateDer::from_pem_slice(leaf.pem.as_bytes()).unwrap();
                let (_, parsed) = x509_parser::parse_x509_certificate(&der).unwrap();
                parsed.raw_serial().to_vec()
            })
            .collect();
        for serial in &serials {
            assert_eq!(serial.len(), 16, "{serial:02x?}");
            // The first bit is 0 for a positive number, and the next one is
            // 1 for a number of 16 bytes.
            assert_eq!(serial[0] & 0xc0, 0x40, "{serial:02x?}");
        }
        // No byte has one value in all the serial numbers.
        for at in 0..16 {
            let first = serials[0][at];
            assert!(serials.iter().any(|serial| serial[at] != first), "{at}");
        }
    }

    #[test]
    fn a_ca_with_a_key_of_each_kind_signs_a_leaf() {
        let keys = [
            KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256),
            KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384),
            KeyPair::generate_for(&rcgen::PKCS_ED25519),
            KeyPair::generate_rsa_for(&rcgen::PKCS_RSA_SHA256, RsaKeySize::_2048),
        ];
        let client = spki_der(&client_key().1).unwrap();
        for key in keys {
            let (certificate, key) = signed_with(ca_params("agents"), &key.unwrap());
            let issuer = Issuer::new(&certificate, &key).unwrap();
            let leaf = issuer.sign(&client).unwrap();
            verify_client(&certificate, &leaf.pem).unwrap();
        }
    }

    #[test]
    fn an_issuer_needs_the_certificate_and_the_key_of_a_ca() {
        let (certificate, key) = ca("agents");
        assert!(Issuer::new(&certificate, &key).is_ok());
        let err = Issuer::new(&certificate, "no key").err().unwrap();
        assert_eq!(err, NO_KEY);
        let err = Issuer::new("no certificate", &key).err().unwrap();
        assert!(err.starts_with("the certificate: "), "{err}");
        // The key of another CA of the same name.
        let (_, other_key) = ca("agents");
        assert_eq!(
            Issuer::new(&certificate, &other_key).err().unwrap(),
            "the key: it is not the key of the certificate"
        );
    }

    #[test]
    fn an_error_of_the_load_has_no_text_of_the_key_file() {
        let p256 = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let ed25519 = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        // The curve P-256, as the EC PARAMETERS block names it.
        let parameters = pem(
            "EC PARAMETERS",
            &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07],
        );
        // Each key file with the key that it has.
        let files = [
            ("PKCS#8 P-256", &p256, p256.serialize_pem()),
            ("SEC1 P-256", &p256, sec1(&p256)),
            ("PKCS#8 Ed25519", &ed25519, ed25519.serialize_pem()),
        ];
        for (kind, key, file) in files {
            let certificate = ca_params("agents").self_signed(key).unwrap().pem();
            assert!(Issuer::new(&certificate, &file).is_ok(), "{kind}");
            let lines: Vec<&str> = file.lines().collect();
            let (first, body) = (lines[0], &lines[1..lines.len() - 1]);
            let broken = [
                (
                    "an empty line in the body",
                    file.replacen(body[0], &format!("{}\n", body[0]), 1),
                ),
                ("the first half", file[..file.len() / 2].to_string()),
                (
                    "the end of another block",
                    format!("{first}\n{}\n-----END CERTIFICATE-----\n", body.join("\n")),
                ),
                ("the parameters first", format!("{parameters}{file}")),
            ];
            for (form, broken) in broken {
                let err = Issuer::new(&certificate, &broken).err().unwrap();
                // No 12 characters of a line of the body.
                let leak = |line: &&str| {
                    let mut runs = line.as_bytes().windows(12);
                    runs.any(|run| err.contains(std::str::from_utf8(run).unwrap()))
                };
                assert!(!body.iter().any(leak), "{kind}, {form}");
                assert_eq!(err, NO_KEY, "{kind}, {form}");
            }
        }
    }

    #[test]
    fn an_issuer_is_a_ca_that_can_sign_a_certificate() {
        // The certificate of a CA with one change, and its own key.
        let load = |change: fn(&mut CertificateParams)| {
            let mut params = ca_params("agents");
            change(&mut params);
            let (certificate, key) = signed(params);
            Issuer::new(&certificate, &key).err()
        };
        fn extension(oid: &[u64], content: &[u8]) -> Vec<CustomExtension> {
            vec![CustomExtension::from_oid_content(oid, content.to_vec())]
        }
        let refused = |text: &str| Some(format!("the certificate: {text}"));
        assert_eq!(load(|_| {}), None);

        // No basic constraints, and the ones of a leaf.
        let no_ca = refused("it is not the certificate of a CA");
        assert_eq!(load(|params| params.is_ca = IsCa::NoCa), no_ca);
        assert_eq!(load(|params| params.is_ca = IsCa::ExplicitNoCa), no_ca);
        assert_eq!(
            load(|params| params.key_usages = vec![KeyUsagePurpose::CrlSign]),
            refused("its key usage has no keyCertSign")
        );
        // An extension with the OID and not the form.
        assert_eq!(
            load(|params| {
                params.is_ca = IsCa::NoCa;
                params.custom_extensions = extension(&[2, 5, 29, 19], &[0xff]);
            }),
            refused("its basic constraints do not parse")
        );
        assert_eq!(
            load(|params| {
                params.key_usages = Vec::new();
                params.custom_extensions = extension(&[2, 5, 29, 15], &[0xff]);
            }),
            refused("its key usage does not parse")
        );
        // The basic constraints of a CA, two times. The proof refuses this
        // CA too, and this is not its text.
        let twice = load(|params| {
            params.custom_extensions = extension(&[2, 5, 29, 19], &[0x30, 3, 1, 1, 0xff]);
        });
        let twice = twice.unwrap();
        assert!(twice.starts_with("the certificate: "), "{twice}");
        assert!(!twice.contains("TLS client certificate"), "{twice}");

        // A CA with no key usage, as openssl makes one from `CA:TRUE` only.
        let mut params = ca_params("agents");
        params.key_usages = Vec::new();
        let (certificate, key) = signed(params);
        let der = CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap();
        let (_, parsed) = x509_parser::parse_x509_certificate(&der).unwrap();
        assert!(parsed.key_usage().unwrap().is_none());
        let issuer = Issuer::new(&certificate, &key).unwrap();
        let leaf = issuer.sign(&spki_der(&client_key().1).unwrap()).unwrap();
        verify_client(&certificate, &leaf.pem).unwrap();
    }

    #[test]
    fn an_issuer_is_a_ca_whose_certificates_the_front_takes() {
        // What the load says, with the reason of the check at its end.
        let refused = |(certificate, key): (String, String), reason: &str| {
            let err = Issuer::new(&certificate, &key).err().unwrap();
            let text = "the certificate: a certificate that it signs does not pass the check \
                        of a TLS client certificate: ";
            assert!(err.starts_with(text), "{err}");
            assert!(err[text.len()..].contains(reason), "{err}");
        };
        let subject = |certificate: &str| {
            let der = CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap();
            let (_, parsed) = x509_parser::parse_x509_certificate(&der).unwrap();
            parsed.subject().to_string()
        };

        // A name with the type OU two times. rcgen has one attribute of a
        // type in a name, so the second one has its type as a custom one.
        let mut params = ca_params("agents");
        params.distinguished_name = name(&[
            (DnType::OrganizationName, "example"),
            (DnType::OrganizationalUnitName, "one"),
            (DnType::CustomDnType(vec![2, 5, 4, 11]), "two"),
            (DnType::CommonName, "agents"),
        ]);
        let ca = signed(params);
        assert_eq!(subject(&ca.0), "O=example, OU=one, OU=two, CN=agents");
        refused(ca, "UnknownIssuer");

        // A name with the type DC two times. The second one stands in with
        // the next OID, which differs in its last byte.
        let dc = |last: u64| DnType::CustomDnType(vec![0, 9, 2342, 19_200_300, 100, 1, last]);
        let mut params = ca_params("agents");
        params.distinguished_name = name(&[
            (dc(25), "example"),
            (dc(26), "com"),
            (DnType::CommonName, "agents"),
        ]);
        let oid = [0x09, 0x92, 0x26, 0x89, 0x93, 0xf2, 0x2c, 0x64, 0x01, 0x19];
        let stand_in = [&oid[..9], &[0x1a]].concat();
        let ca = ca_with_type(params, &stand_in, &oid);
        assert_eq!(subject(&ca.0), "DC=example, DC=com, CN=agents");
        refused(ca, "UnknownIssuer");

        // A name constraint on the directory name, which permits the name
        // of each agent, and one on the DNS name.
        let constrained = |subtree: GeneralSubtree| {
            let mut params = ca_params("agents");
            params.name_constraints = Some(NameConstraints {
                permitted_subtrees: vec![subtree],
                excluded_subtrees: Vec::new(),
            });
            signed(params)
        };
        let directory = name(&[(DnType::CommonName, "openshell-substrate-agent")]);
        refused(
            constrained(GeneralSubtree::DirectoryName(directory)),
            "NameConstraintViolation",
        );
        let (certificate, key) = constrained(GeneralSubtree::DnsName("example.com".to_string()));
        assert!(Issuer::new(&certificate, &key).is_ok());
    }

    #[test]
    fn a_leaf_ends_when_its_ca_ends() {
        let (certificate, key) = ca_until(end());
        let now = end() - 30 * DAY;
        let issuer = Issuer::new(&certificate, &key).unwrap();
        let key = spki_der(&client_key().1).unwrap();
        let leaf = issuer.sign_at(&key, now).unwrap();

        assert_eq!(validity(&certificate).1, seconds(end()));
        assert_eq!(validity(&leaf.pem), (seconds(now) - 300, seconds(end())));
        // The front takes it to the last second of the CA.
        let at = |time: SystemTime| {
            let time = UnixTime::since_unix_epoch(time.duration_since(UNIX_EPOCH).unwrap());
            verify_client_at(&certificate, &leaf.pem, time)
        };
        assert_eq!(at(end()), Ok(()));
        assert!(at(end() + SECOND).is_err());
    }

    #[test]
    fn a_ca_that_ends_in_less_than_a_day_signs_nothing() {
        let (certificate, key) = ca_until(end());
        let issuer = Issuer::new(&certificate, &key).unwrap();
        let key = spki_der(&client_key().1).unwrap();
        // A day to the end, to the second.
        assert_eq!(issuer.check_at(end() - DAY), Ok(()));
        assert!(issuer.sign_at(&key, end() - DAY).is_ok());
        for now in [end() - DAY + SECOND, end(), end() + 30 * DAY] {
            assert_eq!(issuer.check_at(now), Err(refusal(END_TEXT)));
            assert_eq!(issuer.sign_at(&key, now), Err(refusal(END_TEXT)));
        }
    }

    #[test]
    fn an_issuer_checks_and_signs_at_the_time_of_its_clock() {
        let (certificate, key) = ca_until(end());
        let now = Arc::new(std::sync::Mutex::new(end() - 30 * DAY));
        let clock = now.clone();
        let issuer =
            Issuer::new_with_clock(&certificate, &key, move || *clock.lock().unwrap()).unwrap();
        let key = spki_der(&client_key().1).unwrap();
        assert_eq!(issuer.check(), Ok(()));
        let leaf = issuer.sign(&key).unwrap();
        assert_eq!(validity(&leaf.pem).0, seconds(end() - 30 * DAY) - 300);

        *now.lock().unwrap() = end() - DAY + SECOND;
        assert_eq!(issuer.check(), Err(refusal(END_TEXT)));
        assert_eq!(issuer.sign(&key), Err(refusal(END_TEXT)));
    }

    #[test]
    fn a_ca_near_its_end_or_after_it_loads_and_signs_nothing() {
        let key = spki_der(&client_key().1).unwrap();
        // The clock of the driver.
        let now = SystemTime::now();
        let load = |end: SystemTime| {
            let (certificate, key) = ca_until(end);
            Issuer::new(&certificate, &key).unwrap()
        };
        let issuer = load(now + DAY + HOUR);
        assert_eq!(issuer.check(), Ok(()));
        assert!(issuer.sign(&key).is_ok());
        // In its last day, an hour and a year after its end, and with an
        // end before the dates of the proof.
        for end in [
            now + DAY - HOUR,
            now - HOUR,
            now - 365 * DAY,
            UNIX_EPOCH + DAY,
        ] {
            let issuer = load(end);
            for refused in [issuer.check().unwrap_err(), issuer.sign(&key).unwrap_err()] {
                assert!(
                    refused.starts_with("the certificate of the CA is valid until "),
                    "{refused}"
                );
                assert!(
                    refused.ends_with(", and that is less than 24 h from now"),
                    "{refused}"
                );
            }
        }
    }

    #[test]
    fn a_ca_that_is_not_valid_yet_loads() {
        let mut params = ca_params("agents");
        params.not_before = date(SystemTime::now() + DAY).unwrap();
        let (certificate, key) = signed(params);
        let issuer = Issuer::new(&certificate, &key).unwrap();
        assert_eq!(issuer.check(), Ok(()));
    }
}
