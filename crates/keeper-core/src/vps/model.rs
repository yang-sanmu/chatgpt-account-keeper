#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsConfig {
    pub id: Option<String>,
    pub tag: String,
    pub host: String,
    pub ssh_port: u16,
    pub ssh_user: String,
    pub ssh_auth_type: String,
    pub ssh_key_path: Option<String>,
    pub save_ssh_secret: bool,
    pub vless_port: u16,
    pub hy2_port: u16,
    pub sni_domain: String,
    pub optimize_system: bool,
    pub clone_source_id: Option<String>,
    pub note: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsSecret {
    pub password: Option<String>,
    pub private_key_pem: Option<String>,
    pub passphrase: Option<String>,
    pub sudo_password: Option<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsSave {
    pub config: VpsConfig,
    pub secret: Option<VpsSecret>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsNode {
    pub id: String,
    pub config: VpsConfig,
    pub deploy_status: String,
    pub probe_status: String,
    pub verify_status: String,
    pub proxy_import_status: String,
    pub detected_ip: Option<String>,
    pub sing_box_version: Option<String>,
    pub last_probe: Option<VpsProbe>,
    pub last_verify: Option<VpsVerify>,
    pub last_verify_at: Option<String>,
    pub last_error: Option<String>,
    pub has_credentials: bool,
    pub vless_id: Option<String>,
    pub hy2_id: Option<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsProbe {
    pub interface: Option<String>,
    pub success: u32,
    pub min_ms: Option<u32>,
    pub avg_ms: Option<u32>,
    pub max_ms: Option<u32>,
    pub ssh_error: Option<String>,
    pub tls: String,
    pub http_status: Option<u16>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsTunnel {
    pub delay_ms: Option<u32>,
    pub exit_ip: Option<String>,
    pub warning: Option<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsVerify {
    pub http_status: Option<u16>,
    pub tls_error: Option<String>,
    pub vless: VpsTunnel,
    pub hy2: VpsTunnel,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsChallenge {
    pub id: String,
    pub host: String,
    pub port: u16,
    pub key_type: String,
    pub fingerprint: String,
    pub previous: Option<String>,
    pub nonce: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsSshHost {
    pub aliases: Vec<String>,
    pub host: String,
    pub user: String,
    pub port: u16,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsList {
    pub nodes: Vec<VpsNode>,
    pub ssh_hosts: Vec<VpsSshHost>,
    pub environment: crate::network::NetworkEnvironmentDto,
    pub challenges: Vec<VpsChallenge>,
    pub active: Vec<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsRun {
    pub id: String,
    pub action: String,
    pub status: String,
    pub log: String,
    pub error: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsStart {
    pub id: String,
    pub ephemeral_ssh_secret: Option<VpsSecret>,
    pub test_tls: bool,
    pub system_ssh: bool,
    pub cleanup_remote: bool,
    pub allow_warning: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsImport {
    pub id: String,
    pub replace_source: bool,
    pub vless: bool,
    pub hy2: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsRender {
    pub id: String,
    pub merge: bool,
    pub domains: Vec<String>,
    pub networks: Vec<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsFile {
    pub name: String,
    pub content: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsArtifacts {
    pub files: Vec<VpsFile>,
    pub links: Vec<String>,
    pub qr_codes: Vec<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VpsPoolPreview {
    pub path: String,
    pub source_sha256: String,
    pub added: u32,
    pub updated: u32,
    pub kept: u32,
    pub content_sha256: String,
}

// Server output is intentionally absent from the IPC type graph.
#[derive(serde::Deserialize, serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Deployment {
    pub uuid: String,
    pub private_key: String,
    pub public_key: String,
    pub short_id: String,
    pub hy2_pass: String,
    pub cert_fingerprint: String,
    pub cert_b64: String,
    pub key_b64: String,
    pub sing_box_version: String,
}
