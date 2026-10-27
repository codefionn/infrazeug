//! Difference between two SBOMs of one machine.
//!
//! Components are keyed by (parent, kind, name, arch, discriminator), where
//! the parent is the chain of containing components (empty at top level), so
//! a package inside an image is compared with the same package in the same
//! image only. Nested components are reported on their own with the parent's
//! name.
//!
//! The key's last part is a discriminator. The
//! discriminator is `release/namespace` for helm charts, so two releases of
//! one chart stay apart, and empty otherwise. A key is "changed" when the
//! version or the digest differs. If a snapshot holds several components
//! under one key, they are paired in sorted order; the surplus counts as
//! added or removed.

use std::collections::BTreeMap;
use std::ops::Deref;

use crate::{Component, ComponentKind, Sbom};

/// (parent path, kind, name, arch, discriminator). The parent path is empty
/// for top-level components and joins the keys of the ancestors otherwise, so
/// the same package inside two images stays apart.
type Key = (String, ComponentKind, String, Option<String>, String);

/// A component with the name of the component that contains it, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Name of the direct parent (an image, k3s, ...); `None` at top level.
    pub parent: Option<String>,
    /// The component itself, without its children (they are items of their own).
    pub component: Component,
}

impl Deref for Item {
    type Target = Component;
    fn deref(&self) -> &Component {
        &self.component
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub parent: Option<String>,
    pub before: Component,
    pub after: Component,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Diff {
    pub added: Vec<Item>,
    pub removed: Vec<Item>,
    pub changed: Vec<Change>,
}

impl Diff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

fn key_part(c: &Component) -> String {
    format!("{:?}/{}/{}", c.kind, c.name, disc(c))
}

fn disc(c: &Component) -> String {
    if c.kind == ComponentKind::HelmChart {
        let p = |k: &str| c.properties.get(k).map(String::as_str).unwrap_or("");
        format!(
            "{}/{}",
            p("infrazeug:helm:release"),
            p("infrazeug:helm:namespace")
        )
    } else {
        String::new()
    }
}

struct Entry<'a> {
    parent: Option<&'a Component>,
    c: &'a Component,
}

fn collect<'a>(
    list: &'a [Component],
    parent: Option<&'a Component>,
    path: &str,
    m: &mut BTreeMap<Key, Vec<Entry<'a>>>,
) {
    for c in list {
        let key = (
            path.to_string(),
            c.kind,
            c.name.clone(),
            c.arch.clone(),
            disc(c),
        );
        m.entry(key).or_default().push(Entry { parent, c });
        let sub = format!("{path}>{}", key_part(c));
        collect(&c.children, Some(c), &sub, m);
    }
}

fn group(s: &Sbom) -> BTreeMap<Key, Vec<Entry<'_>>> {
    let mut m = BTreeMap::new();
    collect(&s.components, None, "", &mut m);
    for v in m.values_mut() {
        v.sort_by(|a, b| {
            (&a.c.version, &a.c.digest, &a.c.purl).cmp(&(&b.c.version, &b.c.digest, &b.c.purl))
        });
    }
    m
}

fn item(e: &Entry<'_>) -> Item {
    let mut component = e.c.clone();
    component.children.clear();
    Item {
        parent: e.parent.map(|p| p.name.clone()),
        component,
    }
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
                    if old.c.version != new.c.version || old.c.digest != new.c.digest {
                        let (o, n) = (item(old), item(new));
                        d.changed.push(Change {
                            parent: n.parent,
                            before: o.component,
                            after: n.component,
                        });
                    }
                }
                None => d.removed.push(item(old)),
            }
        }
    }
    for (k, news) in &gb {
        let n_old = ga.get(k).map_or(0, Vec::len);
        d.added.extend(news.iter().skip(n_old).map(item));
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
            children: Vec::new(),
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

    #[test]
    fn nested_components_are_keyed_by_parent() {
        let app = ComponentKind::Application;
        let mk = |parent: &str, child_ver: &str| {
            let mut p = c(app, parent, "1");
            p.arch = None;
            let mut k = c(app, "containerd", child_ver);
            k.arch = None;
            p.children.push(k);
            p
        };
        let a = sbom(vec![mk("k3s", "1.7.1"), mk("rke2", "1.7.1")]);
        let b = sbom(vec![mk("k3s", "1.7.2"), mk("rke2", "1.7.1")]);
        let d = diff(&a, &b);
        assert_eq!(d.changed.len(), 1);
        assert_eq!(d.changed[0].parent.as_deref(), Some("k3s"));
        assert_eq!(d.changed[0].after.version.as_deref(), Some("1.7.2"));
        assert!(d.added.is_empty() && d.removed.is_empty());
        // A child that moves to another parent is removed there and added here.
        let moved = sbom(vec![mk("k3s", "1.7.1")]);
        let d = diff(&a, &moved);
        assert_eq!(d.removed.len(), 2);
        assert!(d.removed.iter().all(|i| !i.component.name.is_empty()));
        assert!(d
            .removed
            .iter()
            .any(|i| i.parent.as_deref() == Some("rke2")));
    }
}
