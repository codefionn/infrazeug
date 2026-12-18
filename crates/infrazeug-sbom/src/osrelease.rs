//! Parser for `/etc/os-release`.

use crate::model::Distro;

fn unquote(v: &str) -> String {
    let v = v.trim();
    let b = v.as_bytes();
    if b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0] {
        v[1..v.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        v.to_string()
    }
}

/// Parse os-release text. Returns `None` when there is no `ID` (the spec
/// default is `linux`, but an SBOM subject without an ID is not useful).
pub fn parse(text: &str) -> Option<Distro> {
    let mut d = Distro::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = unquote(v);
        match k.trim() {
            "ID" => d.id = v.to_lowercase(),
            "VERSION_ID" if !v.is_empty() => d.version_id = Some(v),
            "PRETTY_NAME" if !v.is_empty() => d.pretty_name = Some(v),
            "ID_LIKE" => d.id_like = v.split_whitespace().map(str::to_lowercase).collect(),
            _ => {}
        }
    }
    (!d.id.is_empty()).then_some(d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PackageManager;

    #[test]
    fn debian() {
        let d = parse(include_str!("../tests/fixtures/os-release.debian")).unwrap();
        assert_eq!(d.id, "debian");
        assert_eq!(d.version_id.as_deref(), Some("12"));
        assert_eq!(
            d.pretty_name.as_deref(),
            Some("Debian GNU/Linux 12 (bookworm)")
        );
        assert_eq!(d.qualifier(), "debian-12");
        assert_eq!(d.package_manager(), Some(PackageManager::Dpkg));
    }

    #[test]
    fn missing_version_id() {
        let d = parse(include_str!("../tests/fixtures/os-release.sid")).unwrap();
        assert_eq!(d.version_id, None);
        assert_eq!(d.qualifier(), "debian");
    }

    #[test]
    fn id_like_decides_family() {
        let d = parse(include_str!("../tests/fixtures/os-release.mint")).unwrap();
        assert_eq!(d.id, "mydistro");
        assert_eq!(d.id_like, vec!["rhel", "fedora"]);
        assert_eq!(d.package_manager(), Some(PackageManager::Rpm));
    }

    #[test]
    fn alpine_and_garbage() {
        let d = parse("ID=alpine\nVERSION_ID=3.19.1\n").unwrap();
        assert_eq!(d.package_manager(), Some(PackageManager::Apk));
        let d = parse("NAME=\"Arch Linux\"\nID=arch\n").unwrap();
        assert_eq!(d.package_manager(), Some(PackageManager::Pacman));
        let d = parse("ID=cachyos\nID_LIKE=arch\n").unwrap();
        assert_eq!(d.package_manager(), Some(PackageManager::Pacman));
        assert!(parse("").is_none());
        assert!(parse("not a file\n#comment\n").is_none());
    }
}
