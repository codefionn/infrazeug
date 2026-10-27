//! Difference between two SBOMs of one machine.
//!
//! Components are keyed by (kind, name, arch, discriminator). The
//! discriminator is `release/namespace` for helm charts, so two releases of
//! one chart stay apart, and empty otherwise. A key is "changed" when the
//! version or the digest differs. If a snapshot holds several components
//! under one key, they are paired in sorted order; the surplus counts as
//! added or removed.

use std::collections::BTreeMap;

use crate::{Component, ComponentKind, Sbom};

type Key = (ComponentKind, String, Option<String>, String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub before: Component,
    pub after: Component,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Diff {
    pub added: Vec<Component>,
    pub removed: Vec<Component>,
    pub changed: Vec<Change>,
}

impl Diff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

fn key(c: &Component) -> Key {
    let disc = if c.kind == ComponentKind::HelmChart {
        let p = |k: &str| c.properties.get(k).map(String::as_str).unwrap_or("");
        format!(
            "{}/{}",
            p("infrazeug:helm:release"),
            p("infrazeug:helm:namespace")
        )
    } else {
        String::new()
    };
    (c.kind, c.name.clone(), c.arch.clone(), disc)
}

fn group(s: &Sbom) -> BTreeMap<Key, Vec<&Component>> {
    let mut m: BTreeMap<Key, Vec<&Component>> = BTreeMap::new();
    for c in &s.components {
        m.entry(key(c)).or_default().push(c);
    }
    for v in m.values_mut() {
        v.sort_by(|a, b| (&a.version, &a.digest, &a.purl).cmp(&(&b.version, &b.digest, &b.purl)));
    }
    m
}

/// Compare `a` (older) with `b` (newer). Output is sorted by key.
pub fn diff(a: &Sbom, b: &Sbom) -> Diff {
    let (ga, gb) = (group(a), group(b));
    let mut d = Diff::default();
    for (k, olds) in &ga {
        let news = gb.get(k).map(Vec::as_slice).unwrap_or(&[]);
        for (i, old) in olds.iter().enumerate() {
            match news.get(i) {
                Some(new) => {
                    if old.version != new.version || old.digest != new.digest {
                        d.changed.push(Change {
                            before: (*old).clone(),
                            after: (*new).clone(),
                        });
                    }
                }
                None => d.removed.push((*old).clone()),
            }
        }
    }
    for (k, news) in &gb {
        let n_old = ga.get(k).map_or(0, Vec::len);
        d.added
            .extend(news.iter().skip(n_old).map(|c| (*c).clone()));
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(kind: ComponentKind, name: &str, ver: &str) -> Component {
        Component {
            kind,
            name: name.into(),
            version: Some(ver.into()),
            purl: format!("pkg:x/{name}@{ver}"),
            arch: Some("amd64".into()),
            digest: None,
            properties: BTreeMap::new(),
        }
    }

    fn sbom(cs: Vec<Component>) -> Sbom {
        Sbom {
            machine: "m".into(),
            generated_at: None,
            distro: None,
            components: cs,
        }
    }

    #[test]
    fn added_removed_changed() {
        let os = ComponentKind::OsPackage;
        let a = sbom(vec![
            c(os, "keep", "1"),
            c(os, "gone", "1"),
            c(os, "up", "1"),
        ]);
        let b = sbom(vec![
            c(os, "keep", "1"),
            c(os, "new", "1"),
            c(os, "up", "2"),
        ]);
        let d = diff(&a, &b);
        assert_eq!(d.added.len(), 1);
        assert_eq!(d.added[0].name, "new");
        assert_eq!(d.removed[0].name, "gone");
        assert_eq!(d.changed.len(), 1);
        assert_eq!(d.changed[0].before.version.as_deref(), Some("1"));
        assert_eq!(d.changed[0].after.version.as_deref(), Some("2"));
        assert!(diff(&a, &a).is_empty());
    }

    #[test]
    fn helm_releases_of_one_chart_stay_apart() {
        let mk = |rel: &str, ver: &str| {
            let mut x = c(ComponentKind::HelmChart, "nginx", ver);
            x.arch = None;
            x.properties
                .insert("infrazeug:helm:release".into(), rel.into());
            x.properties
                .insert("infrazeug:helm:namespace".into(), "ns".into());
            x
        };
        let d = diff(
            &sbom(vec![mk("a", "1"), mk("b", "1")]),
            &sbom(vec![mk("a", "1"), mk("b", "2")]),
        );
        assert_eq!(d.changed.len(), 1);
        assert!(d.added.is_empty() && d.removed.is_empty());
    }

    #[test]
    fn digest_only_change_is_changed() {
        let mut x = c(
            ComponentKind::ContainerImage,
            "docker.io/library/nginx",
            "1",
        );
        x.digest = Some("sha256:aa".into());
        let mut y = x.clone();
        y.digest = Some("sha256:bb".into());
        assert_eq!(diff(&sbom(vec![x]), &sbom(vec![y])).changed.len(), 1);
    }

    #[test]
    fn arch_is_part_of_key() {
        let os = ComponentKind::OsPackage;
        let mut x = c(os, "libc", "1");
        let y = x.clone();
        x.arch = Some("i386".into());
        let d = diff(&sbom(vec![x]), &sbom(vec![y]));
        assert_eq!((d.added.len(), d.removed.len(), d.changed.len()), (1, 1, 0));
    }
}
