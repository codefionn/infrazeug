//! Search components across the snapshots of a [`Store`].

use crate::{cyclonedx, glob, Component, ComponentKind, Result, Store};

/// One matching component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// Store name of the machine.
    pub machine: String,
    /// Snapshot stamp the component was found in.
    pub timestamp: String,
    pub component: Component,
    /// The component that contains this one (the image for a package found in
    /// it), without its children; `None` for top-level components.
    pub parent: Option<Component>,
}

/// True when `pattern` (glob, case-insensitive) matches the name or purl.
pub fn component_matches(c: &Component, pattern: &str) -> bool {
    glob::matches(pattern, &c.name) || glob::matches(pattern, &c.purl)
}

/// Search the latest snapshot of each machine (or every snapshot with
/// `all`). `machine` limits the search to one machine, `kind` to one type.
pub fn search(
    store: &Store,
    pattern: &str,
    machine: Option<&str>,
    kind: Option<ComponentKind>,
    all: bool,
) -> Result<Vec<Hit>> {
    let machines = match machine {
        Some(m) => vec![m.to_string()],
        None => store.machines()?,
    };
    let mut hits = Vec::new();
    for m in machines {
        let snaps = store.snapshots(&m)?;
        let take = if all { snaps.len() } else { 1 };
        for snap in snaps.into_iter().take(take) {
            let sbom = cyclonedx::parse(&store.load(&snap)?)?;
            let mut found = Vec::new();
            for top in &sbom.components {
                if kind.is_none_or(|k| k == top.kind) && component_matches(top, pattern) {
                    found.push((top, None));
                }
                for (c, parent) in top.descendants() {
                    if kind.is_none_or(|k| k == c.kind) && component_matches(c, pattern) {
                        found.push((c, Some(parent)));
                    }
                }
            }
            for (c, parent) in found {
                hits.push(Hit {
                    machine: snap.machine.clone(),
                    timestamp: snap.timestamp.clone(),
                    component: c.clone(),
                    parent: parent.map(|p| Component {
                        children: Vec::new(),
                        ..p.clone()
                    }),
                });
            }
        }
    }
    hits.sort_by(|a, b| {
        (
            &a.machine,
            std::cmp::Reverse(&a.timestamp),
            &a.component.name,
            &a.component.version,
        )
            .cmp(&(
                &b.machine,
                std::cmp::Reverse(&b.timestamp),
                &b.component.name,
                &b.component.version,
            ))
    });
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sbom;
    use std::collections::BTreeMap;
    use std::time::{Duration, UNIX_EPOCH};

    fn comp(kind: ComponentKind, name: &str, ver: &str) -> Component {
        Component {
            kind,
            name: name.into(),
            version: Some(ver.into()),
            purl: format!("pkg:deb/debian/{name}@{ver}"),
            arch: None,
            digest: None,
            properties: BTreeMap::new(),
            children: Vec::new(),
        }
    }

    fn seed(store: &Store, machine: &str, at: u64, cs: Vec<Component>) {
        let s = Sbom {
            machine: machine.into(),
            generated_at: None,
            distro: None,
            components: cs,
        };
        store
            .save_at(
                machine,
                &cyclonedx::render(&s, false),
                UNIX_EPOCH + Duration::from_secs(at),
            )
            .unwrap();
    }

    #[test]
    fn latest_only_vs_all() {
        let d = tempfile::tempdir().unwrap();
        let st = Store::new(d.path());
        let os = ComponentKind::OsPackage;
        seed(&st, "a", 1_000_000, vec![comp(os, "openssl", "1")]);
        seed(
            &st,
            "a",
            2_000_000,
            vec![comp(os, "openssl", "2"), comp(os, "curl", "1")],
        );
        seed(&st, "b", 2_000_000, vec![comp(os, "openssl", "3")]);
        let h = search(&st, "openssl*", None, None, false).unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].machine, "a");
        assert_eq!(h[0].component.version.as_deref(), Some("2"));
        assert_eq!(search(&st, "OPENSSL", None, None, true).unwrap().len(), 3);
        assert_eq!(
            search(&st, "openssl", Some("b"), None, false)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            search(&st, "pkg:deb/*/curl@*", None, None, false)
                .unwrap()
                .len(),
            1
        );
        assert!(
            search(&st, "openssl", None, Some(ComponentKind::HelmChart), false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn finds_nested_with_parent() {
        let d = tempfile::tempdir().unwrap();
        let st = Store::new(d.path());
        let mut k3s = comp(ComponentKind::Application, "k3s", "1.30.4");
        k3s.children
            .push(comp(ComponentKind::Application, "containerd", "1.7.17"));
        seed(&st, "n1", 1_000_000, vec![k3s]);
        let h = search(&st, "containerd", None, None, false).unwrap();
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].parent.as_ref().unwrap().name, "k3s");
        assert!(h[0].parent.as_ref().unwrap().children.is_empty());
        let top = search(&st, "k3s", None, None, false).unwrap();
        assert_eq!(top.len(), 1);
        assert!(top[0].parent.is_none());
    }
}
