use std::fs::File;
use std::io::{self, BufReader};

use futures_rustls::{
    rustls,
    rustls::pki_types::{CertificateDer, PrivateKeyDer},
};
use rustls_pemfile::{certs, pkcs8_private_keys, rsa_private_keys};

use crate::config;

pub(super) fn client(cfg: &config::Client) -> io::Result<rustls::ClientConfig> {
    let mut root_cert_store = rustls::RootCertStore::empty();
    let mut pem = BufReader::new(File::open(&cfg.ca_certificate)?);
    for cert in rustls_pemfile::certs(&mut pem) {
        root_cert_store.add(cert?).unwrap();
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(root_cert_store)
        .with_no_client_auth();
    Ok(config)
}

pub(super) fn server(cfg: &config::Server) -> io::Result<rustls::ServerConfig> {
    let key = load_keys(cfg.server_key.clone())?;
    let certs = load_certs(cfg.server_cert.clone())?;
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    Ok(config)
}

fn load_certs(path: String) -> io::Result<Vec<CertificateDer<'static>>> {
    certs(&mut BufReader::new(File::open(path)?)).collect()
}

fn load_keys(path: String) -> io::Result<PrivateKeyDer<'static>> {
    if let Some(key) = pkcs8_private_keys(&mut BufReader::new(File::open(&path)?)).next() {
        return key.map(Into::into);
    }
    if let Some(key) = rsa_private_keys(&mut BufReader::new(File::open(path)?)).next() {
        return key.map(Into::into);
    }
    Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid key"))
}
