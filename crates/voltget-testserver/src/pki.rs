// SPDX-License-Identifier: AGPL-3.0-only
//! A certificate authority for TLS tests (ENG-051): a root, an intermediate,
//! and server certificates it issues the way real ones are issued, with the
//! failures real ones have. Generated per run; trusted only by a test that
//! adds the root (`voltget_core::net::tls::test_roots`).

use rcgen::{
    BasicConstraints, CertificateParams, CertificateRevocationListParams, CrlDistributionPoint, CustomExtension, DistinguishedName, DnType, IsCa,
    Issuer, KeyIdMethod, KeyPair, KeyUsagePurpose, RevokedCertParams, SerialNumber,
};

/// A root and an intermediate below it.
pub struct TestPki {
    pub root_der: Vec<u8>,
    pub intermediate_der: Vec<u8>,
    intermediate: Issuer<'static, KeyPair>,
}

/// What a server presents: its certificate first, then what it sends with it.
#[derive(Clone)]
pub struct ServerCert {
    pub chain: Vec<Vec<u8>>,
    pub key_der: Vec<u8>,
}

/// How a server certificate is issued.
#[derive(Clone, Debug)]
pub struct Leaf {
    pub names: Vec<String>,
    pub serial: u64,
    /// Valid only in 2020: expired today.
    pub expired: bool,
    /// The CRL distribution point it names.
    pub crl_url: Option<String>,
    /// Where its issuer's certificate can be fetched (AIA caIssuers).
    pub issuer_url: Option<String>,
    /// Whether the server sends the intermediate with it.
    pub send_intermediate: bool,
}

impl Default for Leaf {
    fn default() -> Self {
        Self { names: vec!["localhost".into()], serial: 1, expired: false, crl_url: None, issuer_url: None, send_intermediate: true }
    }
}

fn err(e: rcgen::Error) -> std::io::Error {
    std::io::Error::other(format!("test PKI: {e}"))
}

fn ca_params(name: &str) -> std::io::Result<CertificateParams> {
    let mut p = CertificateParams::new(Vec::<String>::new()).map_err(err)?;
    p.distinguished_name = DistinguishedName::new();
    // Unique per authority: chains are built by name, and two authorities
    // of one name would be tried for each other's certificates.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    p.distinguished_name.push(DnType::CommonName, format!("{name} {}-{n}", std::process::id()));
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    p.not_before = rcgen::date_time_ymd(2020, 1, 1);
    p.not_after = rcgen::date_time_ymd(2099, 1, 1);
    Ok(p)
}

/// The DER of an Authority Information Access extension naming `url` as
/// the issuer's certificate (RFC 5280 §4.2.2.1). Short URLs only.
fn aia_issuer(url: &str) -> Vec<u8> {
    let u = url.as_bytes();
    assert!(u.len() < 100, "a short URL");
    // caIssuers: 1.3.6.1.5.5.7.48.2
    let method = [0x06, 0x08, 0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x30, 0x02];
    let mut location = vec![0x86, u.len() as u8];
    location.extend_from_slice(u);
    let mut description = vec![0x30, (method.len() + location.len()) as u8];
    description.extend_from_slice(&method);
    description.extend_from_slice(&location);
    let mut out = vec![0x30, description.len() as u8];
    out.extend_from_slice(&description);
    out
}

impl TestPki {
    pub fn new() -> std::io::Result<Self> {
        let root_key = KeyPair::generate().map_err(err)?;
        let root_params = ca_params("voltget test root")?;
        let root_der = root_params.self_signed(&root_key).map_err(err)?.der().to_vec();
        let root = Issuer::new(root_params, root_key);
        let int_key = KeyPair::generate().map_err(err)?;
        let int_params = ca_params("voltget test intermediate")?;
        let intermediate_der = int_params.signed_by(&int_key, &root).map_err(err)?.der().to_vec();
        Ok(Self { root_der, intermediate_der, intermediate: Issuer::new(int_params, int_key) })
    }

    /// A server certificate, issued by the intermediate.
    pub fn issue(&self, leaf: &Leaf) -> std::io::Result<ServerCert> {
        let key = KeyPair::generate().map_err(err)?;
        let mut p = CertificateParams::new(leaf.names.clone()).map_err(err)?;
        p.distinguished_name = DistinguishedName::new();
        p.distinguished_name.push(DnType::CommonName, leaf.names.first().cloned().unwrap_or_default());
        p.serial_number = Some(SerialNumber::from(leaf.serial));
        if leaf.expired {
            p.not_before = rcgen::date_time_ymd(2020, 1, 1);
            p.not_after = rcgen::date_time_ymd(2021, 1, 1);
        } else {
            p.not_before = rcgen::date_time_ymd(2020, 1, 1);
            p.not_after = rcgen::date_time_ymd(2098, 1, 1);
        }
        if let Some(url) = &leaf.crl_url {
            p.crl_distribution_points = vec![CrlDistributionPoint { uris: vec![url.clone()] }];
        }
        if let Some(url) = &leaf.issuer_url {
            p.custom_extensions.push(CustomExtension::from_oid_content(&[1, 3, 6, 1, 5, 5, 7, 1, 1], aia_issuer(url)));
        }
        p.use_authority_key_identifier_extension = true;
        let cert = p.signed_by(&key, &self.intermediate).map_err(err)?;
        let mut chain = vec![cert.der().to_vec()];
        if leaf.send_intermediate {
            chain.push(self.intermediate_der.clone());
        }
        Ok(ServerCert { chain, key_der: key.serialize_der() })
    }

    /// The intermediate's CRL, revoking `serials`.
    pub fn crl(&self, serials: &[u64]) -> std::io::Result<Vec<u8>> {
        let params = CertificateRevocationListParams {
            this_update: rcgen::date_time_ymd(2020, 1, 1),
            next_update: rcgen::date_time_ymd(2099, 1, 1),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: None,
            revoked_certs: serials
                .iter()
                .map(|s| RevokedCertParams {
                    serial_number: SerialNumber::from(*s),
                    revocation_time: rcgen::date_time_ymd(2021, 1, 1),
                    reason_code: None,
                    invalidity_date: None,
                })
                .collect(),
            key_identifier_method: KeyIdMethod::Sha256,
        };
        Ok(params.signed_by(&self.intermediate).map_err(err)?.der().to_vec())
    }
}
