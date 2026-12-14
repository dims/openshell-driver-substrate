// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The client certificate of the relay in an agent. The agent makes the key
//! of its TLS client and names the public half in its question. The driver
//! signs a certificate for that key with the CA of the agents, which the
//! front of the supervisor pool trusts for a client. The front then asks the
//! driver about the certificate that a connection shows. A certificate ends
//! when the CA ends, so the driver signs none with a CA that ends soon.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair,
    KeyUsagePurpose, PublicKeyData, SerialNumber, SubjectPublicKeyInfo,
};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, UtcOffset};
use tokio_rustls::rustls::pki_types::CertificateDer;
use tokio_rustls::rustls::pki_types::pem::PemObject;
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

/// The DER of the key that `tls_spki` of a question names: 182 lower-case
/// hexadecimal digits of the SubjectPublicKeyInfo of an uncompressed ECDSA
/// P-256 key, and nothing else.
pub fn spki_der(tls_spki: &str) -> Result<Vec<u8>, &'static str> {
    const REFUSED: &str =
        "the key of the TLS client is not the SubjectPublicKeyInfo of a P-256 key";
    let digits = tls_spki.as_bytes();
    let digit = |byte: &u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte);
    if digits.len() != 2 * P256_SPKI_LEN || !digits.iter().all(digit) {
        return Err(REFUSED);
    }
    let der: Vec<u8> = digits
        .chunks(2)
        .map(|pair| {
            let pair = std::str::from_utf8(pair).expect("hexadecimal digits are ASCII");
            u8::from_str_radix(pair, 16).expect("two hexadecimal digits are a byte")
        })
        .collect();
    if der[..P256_SPKI_HEAD.len()] != P256_SPKI_HEAD || der[P256_SPKI_HEAD.len()] != 0x04 {
        return Err(REFUSED);
    }
    Ok(der)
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
}

impl Issuer {
    /// From the certificate of the CA and its key, both in PEM. The key is
    /// the one of the certificate, and the certificate is one of a CA that
    /// can sign a certificate. The dates of the certificate are no reason to
    /// refuse it here: [`Issuer::check`] reads them.
    pub fn new(certificate: &str, key: &str) -> Result<Self, String> {
        let key = KeyPair::from_pem(key).map_err(|e| format!("the key: {e}"))?;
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
        Ok(Self { issuer, not_after })
    }

    /// An error when the CA ends in less than [`MARGIN`] from now. The dates
    /// of a certificate have whole seconds, and the check has that precision.
    pub fn check(&self) -> Result<(), String> {
        self.check_at(SystemTime::now())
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

    /// A client certificate for the key of `spki_der`, which `spki_der`
    /// returned. It ends when the CA ends. A CA that ends in less than
    /// [`MARGIN`] signs nothing.
    pub fn sign(&self, spki_der: &[u8]) -> Result<Leaf, String> {
        self.sign_at(spki_der, SystemTime::now())
    }

    fn sign_at(&self, spki_der: &[u8], now: SystemTime) -> Result<Leaf, String> {
        self.check_at(now)?;
        let key = SubjectPublicKeyInfo::from_der(spki_der).map_err(|e| e.to_string())?;
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, "openshell-substrate-agent");
        params.not_before = date(now - BEFORE)?;
        params.not_after = self.not_after;
        let mut serial: [u8; 16] = random();
        // A positive number of 16 bytes.
        serial[0] = (serial[0] & 0x7f) | 0x40;
        params.serial_number = Some(SerialNumber::from_slice(&serial));
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params.use_authority_key_identifier_extension = true;
        let certificate = params
            .signed_by(&key, &self.issuer)
            .map_err(|e| e.to_string())?;
        Ok(Leaf {
            pem: certificate.pem(),
            sha256: hex(&Sha256::digest(certificate.der())),
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use rcgen::{BasicConstraints, CustomExtension, IsCa};
    use tokio_rustls::rustls::RootCertStore;
    use tokio_rustls::rustls::crypto::aws_lc_rs;
    use tokio_rustls::rustls::pki_types::UnixTime;
    use tokio_rustls::rustls::server::WebPkiClientVerifier;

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

    /// The certificate of `params`, which signs itself, and its key, in PEM.
    fn signed(params: CertificateParams) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        (params.self_signed(&key).unwrap().pem(), key.serialize_pem())
    }

    /// A CA of the name: its certificate and its key, in PEM. It ends in the
    /// year 4096.
    pub(crate) fn ca(name: &str) -> (String, String) {
        signed(ca_params(name))
    }

    /// The CA of the agents with a certificate that ends at `end`.
    fn ca_until(end: SystemTime) -> (String, String) {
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
        let (_, spki) = client_key();
        let der = spki_der(&spki).unwrap();
        assert_eq!(der.len(), 91);
        assert_eq!(hex(&der), spki);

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
        for refused in [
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
            assert!(spki_der(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_leaf_is_a_client_certificate_of_the_ca_of_the_agents_for_the_key_of_the_question() {
        let (ca_certificate, ca_key) = ca("agents");
        let (other_ca, _) = ca("front");
        let issuer = Issuer::new(&ca_certificate, &ca_key).unwrap();
        let (_, spki) = client_key();
        let der = spki_der(&spki).unwrap();
        let leaf = issuer.sign(&der).unwrap();

        // The chain and the use: a client of this CA and of no other one.
        verify_client(&ca_certificate, &leaf.pem).unwrap();
        assert!(verify_client(&other_ca, &leaf.pem).is_err());
        // The key is the one of the question, byte for byte.
        let certificate = CertificateDer::from_pem_slice(leaf.pem.as_bytes()).unwrap();
        assert!(certificate.windows(der.len()).any(|bytes| bytes == der));
        assert_eq!(leaf.sha256, hex(&Sha256::digest(&certificate)));
        assert_eq!(leaf.sha256.len(), 64);

        let (_, parsed) = x509_parser::parse_x509_certificate(&certificate).unwrap();
        assert_eq!(parsed.public_key().raw, der);
        let usage = parsed.extended_key_usage().unwrap().unwrap().value;
        assert!(usage.client_auth && !usage.server_auth && !usage.any);
        assert!(!parsed.is_ca());
        // It is valid from five minutes before the clock of the driver to
        // the end of the CA.
        let now = seconds(SystemTime::now());
        let (from, to) = validity(&leaf.pem);
        assert!((now - 310..=now - 290).contains(&from), "{from} {now}");
        assert_eq!(to, validity(&ca_certificate).1);

        // Each certificate has its own serial number.
        let again = issuer.sign(&der).unwrap();
        assert_ne!(again.sha256, leaf.sha256);
        let again = CertificateDer::from_pem_slice(again.pem.as_bytes()).unwrap();
        let (_, again) = x509_parser::parse_x509_certificate(&again).unwrap();
        assert_ne!(again.raw_serial(), parsed.raw_serial());
        assert_eq!(parsed.raw_serial().len(), 16);
    }

    #[test]
    fn an_issuer_needs_the_certificate_and_the_key_of_a_ca() {
        let (certificate, key) = ca("agents");
        assert!(Issuer::new(&certificate, &key).is_ok());
        let err = Issuer::new(&certificate, "no key").err().unwrap();
        assert!(err.starts_with("the key: "), "{err}");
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
        // The basic constraints of a CA, two times.
        let twice = load(|params| {
            params.custom_extensions = extension(&[2, 5, 29, 19], &[0x30, 3, 1, 1, 0xff]);
        });
        assert!(twice.unwrap().starts_with("the certificate: "));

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
    fn a_leaf_ends_when_its_ca_ends() {
        let (certificate, key) = ca_until(end());
        let now = end() - 30 * DAY;
        let issuer = Issuer::new(&certificate, &key).unwrap();
        let der = spki_der(&client_key().1).unwrap();
        let leaf = issuer.sign_at(&der, now).unwrap();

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
        let der = spki_der(&client_key().1).unwrap();
        // A day to the end, to the second.
        assert_eq!(issuer.check_at(end() - DAY), Ok(()));
        assert!(issuer.sign_at(&der, end() - DAY).is_ok());
        for now in [end() - DAY + SECOND, end(), end() + 30 * DAY] {
            assert_eq!(issuer.check_at(now), Err(refusal(END_TEXT)));
            assert_eq!(issuer.sign_at(&der, now), Err(refusal(END_TEXT)));
        }
    }

    #[test]
    fn a_ca_near_its_end_or_after_it_loads_and_signs_nothing() {
        let der = spki_der(&client_key().1).unwrap();
        // The clock of the driver.
        let now = SystemTime::now();
        let load = |end: SystemTime| {
            let (certificate, key) = ca_until(end);
            Issuer::new(&certificate, &key).unwrap()
        };
        let issuer = load(now + DAY + HOUR);
        assert_eq!(issuer.check(), Ok(()));
        assert!(issuer.sign(&der).is_ok());
        for end in [now + DAY - HOUR, now - HOUR] {
            let issuer = load(end);
            for refused in [issuer.check().unwrap_err(), issuer.sign(&der).unwrap_err()] {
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
}
