//! The CSR proves key possession. Never copy its subject or requested policy
//! into an issued certificate: the verified instance determines the identity.
use crate::Result;
use rcgen::{
    CertificateParams, CertificateSigningRequestParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType,
};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, sync::Arc};
use time::{Duration, OffsetDateTime};
use tokio_rustls::rustls::{
    RootCertStore,
    client::{WebPkiServerVerifier, danger::ServerCertVerifier},
    crypto::ring,
    pki_types::{CertificateDer, UnixTime, pem::PemObject},
    server::WebPkiClientVerifier,
};
use uuid::Uuid;
use x509_cert::{
    Certificate,
    der::oid::AssociatedOid,
    der::{Decode, DecodePem, Encode},
    ext::pkix::{BasicConstraints, NameConstraints, SubjectAltName, name::GeneralName},
    request::{CertReq, ExtensionReq},
};

use super::Issued;

pub(super) struct RequestKey {
    pub digest: String,
    pub name: String,
    key: rcgen::PublicKey,
}

impl RequestKey {
    pub fn parse(pem: &str) -> Result<Self> {
        let req = CertReq::from_pem(pem)?;
        let der = req.to_der()?;
        let attrs = &req.info.attributes;
        let attr = attrs.get(0).ok_or("missing SAN")?;
        if attrs.len() != 1 || attr.oid != ExtensionReq::OID || attr.values.len() != 1 {
            return Err("unexpected CSR attributes".into());
        }
        let extensions =
            ExtensionReq::from_der(&attr.values.get(0).ok_or("missing extension")?.to_der()?)?;
        let [extension] = extensions.0.as_slice() else {
            return Err("unexpected extensions".into());
        };
        if extension.extn_id != SubjectAltName::OID {
            return Err("expected only SAN".into());
        }
        // rcgen verifies the signature before exposing the subject public key.
        let parsed = CertificateSigningRequestParams::from_der(&der.as_slice().into())?;
        let [SanType::DnsName(name)] = parsed.params.subject_alt_names.as_slice() else {
            return Err("expected one DNS identity".into());
        };
        let name = name.to_string();
        if parsed.public_key.algorithm() != &PKCS_ECDSA_P256_SHA256
            || req.info.subject.to_string() != format!("CN={name}")
            || !name.ends_with(".runner.ultra.internal")
            || name.contains('*')
        {
            return Err("wrong key or identity".into());
        }
        Ok(Self {
            digest: format!("{:x}", Sha256::digest(&der)),
            name,
            key: parsed.public_key,
        })
    }
}

pub(super) struct Authority {
    key: KeyPair,
    signer: rcgen::Certificate,
    chain: String,
    pub(super) id: String,
    pub expires: i64,
}

impl Authority {
    pub fn load(dir: &Path) -> Result<Self> {
        let chain = fs::read_to_string(dir.join("issuer.crt"))?;
        let issuer = CertificateDer::from_pem_slice(chain.as_bytes())?;
        let ca = Certificate::from_der(&issuer)?.tbs_certificate;
        let key = KeyPair::from_pem(&fs::read_to_string(dir.join("issuer.key"))?)?;
        let (
            true,
            BasicConstraints {
                ca: true,
                path_len_constraint: Some(0),
            },
        ) = ca.get::<BasicConstraints>()?.ok_or("issuer is not CA")?
        else {
            return Err("invalid issuer CA".into());
        };
        let (true, names) = ca.get::<NameConstraints>()?.ok_or("unconstrained issuer")? else {
            return Err("noncritical constraints".into());
        };
        let permitted = names
            .permitted_subtrees
            .ok_or("missing permitted subtree")?;
        let [subtree] = permitted.as_slice() else {
            return Err("wrong scope".into());
        };
        if !matches!(&subtree.base,GeneralName::DnsName(n) if n.as_str()==".runner.ultra.internal")
            || key.algorithm() != &PKCS_ECDSA_P256_SHA256
            || ca.subject_public_key_info.to_der()? != key.public_key_der()
        {
            return Err("wrong issuer scope or key".into());
        }
        let root = CertificateDer::from_pem_file(dir.join("rpc-ca.crt"))?;
        let root_cert = Certificate::from_der(&root)?.tbs_certificate;
        let now = OffsetDateTime::now_utc();
        let expires = ca
            .validity
            .not_after
            .to_unix_duration()
            .min(root_cert.validity.not_after.to_unix_duration())
            .as_secs() as i64;
        if expires <= now.unix_timestamp()
            || root_cert.validity.not_before.to_unix_duration().as_secs() as i64
                > now.unix_timestamp()
        {
            return Err("RPC root or issuer expired".into());
        }
        // rcgen uses the issuer parameters for signing. Only the original
        // intermediate from the Secret goes on the wire and into verification.
        let signer = CertificateParams::from_ca_cert_der(&issuer)?.self_signed(&key)?;
        let authority = Self {
            key,
            signer,
            chain,
            id: format!("{:x}", Sha256::digest(&issuer)),
            expires,
        };
        let mut roots = RootCertStore::empty();
        roots.add(root)?;
        let roots = Arc::new(roots);
        let provider = Arc::new(ring::default_provider());
        let server =
            WebPkiServerVerifier::builder_with_provider(roots.clone(), provider.clone()).build()?;
        let client = WebPkiClientVerifier::builder_with_provider(roots, provider).build()?;
        let probe_key = KeyPair::generate()?;
        let name = "probe.runner.ultra.internal";
        let leaf = authority.params(name, now)?.signed_by(
            &probe_key,
            &authority.signer,
            &authority.key,
        )?;
        let path = &[issuer];
        server.verify_server_cert(leaf.der(), path, &name.try_into()?, &[], UnixTime::now())?;
        client.verify_client_cert(leaf.der(), path, UnixTime::now())?;
        Ok(authority)
    }

    fn params(&self, name: &str, now: OffsetDateTime) -> Result<CertificateParams> {
        let mut p = CertificateParams::new(vec![name.to_string()])?;
        p.distinguished_name = DistinguishedName::new();
        p.distinguished_name.push(DnType::CommonName, name);
        p.not_before = now - Duration::minutes(1);
        p.not_after =
            (now + Duration::days(30)).min(OffsetDateTime::from_unix_timestamp(self.expires)?);
        if p.not_after <= now {
            return Err("expired issuer".into());
        }
        p.is_ca = rcgen::IsCa::ExplicitNoCa;
        p.use_authority_key_identifier_extension = true;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ClientAuth,
            ExtendedKeyUsagePurpose::ServerAuth,
        ];
        Ok(p)
    }

    pub fn sign(&self, key: &RequestKey) -> Result<Issued> {
        let mut p = self.params(&key.name, OffsetDateTime::now_utc())?;
        let serial = Uuid::new_v4().as_u128();
        p.serial_number = Some(serial.to_be_bytes().to_vec().into());
        let expires_at = p.not_after.unix_timestamp();
        let cert = p.signed_by(&key.key, &self.signer, &self.key)?;
        Ok(Issued {
            certificate: cert.pem(),
            certificate_chain: self.chain.clone(),
            issuer_id: self.id.clone(),
            serial_number: format!("{serial:x}"),
            expires_at,
        })
    }
}
