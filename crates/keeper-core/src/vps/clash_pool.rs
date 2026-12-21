use super::model::*;
use crate::{
    error::CoreError,
    network::yaml_codec::{emit_json_as_yaml, parse_yaml_to_json},
    storage::sealing::restrict_permissions,
    KeeperCore,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};
use uuid::Uuid;

fn io(e: std::io::Error) -> CoreError {
    CoreError::internal(format!("读写节点文件失败：{e}"))
}
pub(crate) fn private_dir(p: &Path) -> Result<(), CoreError> {
    fs::create_dir(p).map_err(io)?;
    restrict_permissions(p)
}
pub(crate) fn write_private(p: &Path, data: &[u8]) -> Result<(), CoreError> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(p)
        .map_err(io)?;
    restrict_permissions(p)?;
    f.write_all(data).and_then(|_| f.sync_all()).map_err(io)
}
fn atomic(p: &Path, data: &[u8]) -> Result<(), CoreError> {
    let tmp = p.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let result = write_private(&tmp, data).and_then(|_| fs::rename(&tmp, p).map_err(io));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
fn destination(folder: Option<String>) -> Result<PathBuf, CoreError> {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    let p = if let Some(dir) = folder {
        PathBuf::from(dir)
    } else {
        let base = if cfg!(windows) {
            std::env::var_os("APPDATA").map(PathBuf::from)
        } else if cfg!(target_os = "macos") {
            home().map(|h| h.join("Library/Application Support"))
        } else {
            std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| home().map(|h| h.join(".config")))
        };
        base.ok_or_else(|| CoreError::validation("请选择 Clash providers 目录"))?
            .join("io.github.clash-verge-rev.clash-verge-rev/providers")
    };
    if !p.is_absolute() {
        return Err(CoreError::validation("请选择绝对路径"));
    }
    Ok(p.join("my-vps.yaml"))
}
fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn read(path: &Path) -> Result<Option<Vec<u8>>, CoreError> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io(e)),
        Ok(m) if m.is_file() && m.len() <= 4_194_304 => Ok(Some(fs::read(path).map_err(io)?)),
        _ => Err(CoreError::validation("节点池必须是小于 4 MiB 的普通文件")),
    }
}
fn pool(
    p: &Path,
    nodes: Vec<Value>,
    expected: Option<&VpsPoolPreview>,
) -> Result<VpsPoolPreview, CoreError> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK
        .lock()
        .map_err(|_| CoreError::internal("节点池锁不可用"))?;
    let src = read(p)?;
    let mut data = if let Some(raw) = &src {
        let s = std::str::from_utf8(raw)
            .map_err(|_| CoreError::validation("节点池需使用 UTF-8"))?
            .trim_start_matches('\u{feff}');
        if s.lines().skip(1).any(|l| l.trim() == "---") {
            return Err(CoreError::validation("不支持多文档节点池"));
        }
        parse_yaml_to_json(s)?
    } else {
        json!({"proxies":[]})
    };
    if data.get("proxies").is_some_and(Value::is_null) {
        data["proxies"] = json!([])
    }
    let items = data
        .get_mut("proxies")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| CoreError::validation("节点池缺少 proxies 列表"))?;
    let mut view = VpsPoolPreview {
        path: p.to_string_lossy().into_owned(),
        source_sha256: src
            .as_deref()
            .map(digest)
            .unwrap_or_else(|| "missing".into()),
        ..Default::default()
    };
    let names: std::collections::HashSet<_> = nodes.iter().map(|n| n["name"].clone()).collect();
    let old_names: std::collections::HashSet<_> = items.iter().map(|n| n["name"].clone()).collect();
    items.retain(|n| !names.contains(&n["name"]));
    view.kept = items.len() as u32;
    for n in nodes {
        if old_names.contains(&n["name"]) {
            view.updated += 1
        } else {
            view.added += 1
        }
        items.push(n);
    }
    let output = emit_json_as_yaml(&data)?;
    view.content_sha256 = digest(output.as_bytes());
    if let Some(old) = expected {
        let conflict = || CoreError::conflict("节点池或部署配置已改变，请重新预览");
        if old.source_sha256 != view.source_sha256
            || old.content_sha256 != view.content_sha256
            || old.path != view.path
        {
            return Err(conflict());
        }
        fs::create_dir_all(p.parent().ok_or_else(conflict)?).map_err(io)?;
        if let Some(raw) = &src {
            atomic(&p.with_extension("yaml.bak"), raw)?
        }
        if read(p)? != src {
            return Err(conflict());
        }
        atomic(p, output.as_bytes())?;
    }
    Ok(view)
}
impl KeeperCore {
    pub fn vps_pool(
        &self,
        r: VpsRender,
        folder: Option<String>,
        expected: Option<VpsPoolPreview>,
    ) -> Result<VpsPoolPreview, CoreError> {
        self.ensure_not_draining()?;
        pool(
            &destination(folder)?,
            self.vps_clients(&r)?.2,
            expected.as_ref(),
        )
    }
    pub fn vps_export(&self, r: VpsRender, folder: String) -> Result<String, CoreError> {
        self.ensure_not_draining()?;
        let path = PathBuf::from(folder);
        if !path.is_absolute() || !path.is_dir() {
            return Err(CoreError::validation("请选择导出目录"));
        }
        let files = self.vps_render(r)?.files;
        let dir = path.join(format!("keeper-vps-{}", Uuid::new_v4().simple()));
        private_dir(&dir)?;
        for f in files {
            write_private(&dir.join(f.name), f.content.as_bytes())?
        }
        Ok(dir.to_string_lossy().into_owned())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn merge_backup_and_conflict() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let p = dir.join("my-vps.yaml");
        let nodes = vec![json!({"name":"one","type":"vless"})];
        let first = pool(&p, nodes.clone(), None).unwrap();
        assert!(!p.exists());
        pool(&p, nodes.clone(), Some(&first)).unwrap();
        let content = fs::read(&p).unwrap();
        assert!(pool(&p, nodes.clone(), Some(&first)).is_err());
        let next = pool(&p, nodes.clone(), None).unwrap();
        assert_eq!((next.added, next.updated), (0, 1));
        pool(&p, nodes, Some(&next)).unwrap();
        assert_eq!(fs::read(p.with_extension("yaml.bak")).unwrap(), content);
        fs::remove_dir_all(dir).unwrap();
    }
}
