# SBOM

infrazeug records a software bill of materials for each machine after a successful real apply, and can audit it against known vulnerabilities. Collection adds no plan nodes and changes no wire types, so plan digests and sealed plans stay the same. A failure on one host is a warning and never fails the apply.

## What is collected

For each Remote or Container machine:

- Host OS packages from dpkg, apk or rpm, plus the distro from `/etc/os-release`.
- For deb packages, the source package name and version (`infrazeug:source-name`, `infrazeug:source-version` component properties). For apk, the origin package. OSV keys distro advisories by source package, so the audit queries with these. Snapshots taken before this was added lack them and fall back to the binary name and version.
- Helm releases and charts from `helm list`, and container images (reference and digest) from `kubectl get pods`, when a helm or kubectl node ran on that machine.

- Applications found by probes and extras (k3s, rke2, helm, kubectl, anything you declare). See "Extra components".

Local machines are skipped unless named in `SbomConfig::include_local`. Helm and kubectl nodes created at runtime by dynamic groups are not seen, so their cluster contents are missing.

Opt out with `--no-sbom`, `INFRAZEUG_SBOM=0`, `SbomConfig::enabled`, or `SbomConfig::exclude` (by machine name).

## Where it is stored

Snapshots are CycloneDX 1.6 JSON:

```
$XDG_DATA_HOME/infrazeug/sbom/<playbook>/<machine>/<timestamp>.cdx.json
$XDG_DATA_HOME/infrazeug/sbom/<playbook>/<machine>/latest.cdx.json
```

`XDG_DATA_HOME` falls back to `$HOME/.local/share`. `<playbook>` is the `RunConfig` name, or `SbomConfig::store_name`. `SbomConfig::store_root` replaces the whole directory. The newest 10 snapshots per machine are kept (`SbomConfig::keep`). Audit results live next to the snapshot as `<timestamp>.vex.json` and are deleted together with it.

`SbomConfig::repo_dir` writes a deterministic `<machine>.cdx.json` (or `.spdx.json` with `repo_format`) for committing. infrazeug never runs git on it.

## Extra components

Some software is not in a package database: k3s is a single binary, and it bundles Kubernetes and containerd. Extras add such software to the SBOM as `application` components. Each extra applies to the machines a selector matches, by name, group or tag.

```rust
use infrazeug_api::{MachineSelector, RunConfig, SbomExtra};

let config = RunConfig::new("infra")
    // A fixed version.
    .sbom_extra(
        MachineSelector::name("vault-1"),
        SbomExtra::fixed("vault", "1.15.0").osv("Go", "github.com/hashicorp/vault"),
    )
    // A version read from a command on every machine in the group "k3s".
    .sbom_extra(
        MachineSelector::group("k3s"),
        SbomExtra::probe("cilium", ["cilium", "version", "--client"], r"cilium-cli: v(\d+\.\d+\.\d+)")
            .purl("pkg:github/cilium/cilium-cli@v{version}")
            .osv("Go", "github.com/cilium/cilium-cli"),
    );
```

`SbomConfig::sbom_extra` does the same on the bundle's config. Extras from `RunConfig` and the bundle are merged as a union.

Selectors: `MachineSelector::name`, `group`, `tag` (`key` or `key=value`) and `All`. A group name that no group has matches nothing, silently.

A probe runs its argv on the machine, which must not change anything. The regex needs exactly one capture group, which is the version. In `purl` and `cpe`, `{version}` is replaced with the captured text. The program is run only if `command -v` finds it. A missing program is skipped without a message. If the program exists and exits non-zero, or the output does not match, the component is left out and the machine gets `warning: sbom: <machine>: probe <name> failed: ...`.

### Built-in probes

These run on every eligible machine and need no setup. Turn them off with `SbomConfig::builtin_probes(false)` or `RunConfig::sbom_builtin_probes(false)`.

| Program | Command | Component | OSV |
| --- | --- | --- | --- |
| k3s | `k3s --version` | `pkg:github/k3s-io/k3s` | Go `github.com/k3s-io/k3s` |
| k3s | same output, the Kubernetes part of `v1.30.4+k3s1` | `kubernetes`, nested under k3s | Go `k8s.io/kubernetes` |
| k3s | `k3s ctr version` (server, else client) | `containerd`, nested under k3s | Go `github.com/containerd/containerd` |
| rke2 | `rke2 --version` | `pkg:github/rancher/rke2` | Go `github.com/rancher/rke2` |
| helm | `helm version --template '{{.Version}}'` | `pkg:github/helm/helm` | Go `helm.sh/helm/v3` |
| kubectl | `kubectl version --client -o json` | `pkg:github/kubernetes/kubernetes` | Go `k8s.io/kubernetes` |

The nested components carry `infrazeug:bundled-in=k3s`. `k3s ctr` needs the containerd socket, so it uses the `sudo` or `env` prefix of a `k3s kubectl` node on that machine, if there was one. Without that prefix and without root, it fails and you get a warning. k3s and Kubernetes are still recorded.

### Versions and OSV

For a component mapped to the Go ecosystem, `version` is stored the way OSV expects: no leading `v` and no `+build` metadata, so `v1.30.4+k3s1` becomes `1.30.4`. The text as printed is kept in the `infrazeug:version-raw` property. OSV answered the same advisories for `1.30.4` and `v1.30.4+k3s1` when checked by hand against api.osv.dev. Prerelease parts stay, so containerd `v1.7.17-k3s1` is queried as `1.7.17-k3s1`. Semver sorts that before `1.7.17`, which can report advisories fixed in 1.7.17. Treat such a finding on a k3s-bundled containerd as a prompt to check, not proof.

Extras with an OSV mapping are audited. The mapping is kept in the `infrazeug:osv:ecosystem` and `infrazeug:osv:name` properties. An extra without one is listed as unchecked.

### Nested components

A component can contain others. CycloneDX output nests them under `components`, with `bom-ref` values that include the parent. SPDX output lists them as packages with a `CONTAINS` relationship from the parent. `query` also matches nested components and shows the parent in a `VIA` column (`via` in JSON). `show` indents children under their parent. `diff` compares a nested component only with the same one under the same parent, and prints `name (in parent)`.

Snapshots written before nesting existed load unchanged. Application components carry the marker property `infrazeug:kind=application`, because helm charts use the same CycloneDX type. Without the marker, `application` means a helm chart.

## CLI

```
infrazeug sbom [--store DIR] list  [--machine M] [--format table|json]
infrazeug sbom [--store DIR] show  MACHINE [--at TS] [--format table|json|cyclonedx|spdx]
infrazeug sbom [--store DIR] query PATTERN [--machine M] [--type os|helm|image|app] [--at-all] [--format table|json]
infrazeug sbom [--store DIR] diff  MACHINE [A] [B] [--format table|json]
infrazeug sbom [--store DIR] audit [--machine M] [--at TS] [--offline] [--min-severity low|medium|high|critical]
                                   [--format table|json|sarif] [--ignore-file PATH] [--output PATH]
```

`TS` is a stamp like `20261027T101500Z` or RFC3339 UTC. `query` takes a case-insensitive glob (`*`, `?`) matched against the package name and the purl. By default it searches the latest snapshot of each machine.

## Audit

`sbom audit` checks the latest snapshot of each machine (or `--machine`, `--at`) against OSV.dev. It sends `POST /v1/querybatch` (1000 queries per request, following page tokens), then `GET /v1/vulns/{id}` for each hit. The base URL is `https://api.osv.dev`, or `INFRAZEUG_OSV_URL` when set.

OS packages are queried by name, version and ecosystem, not by purl. The ecosystem comes from the distro:

| Distro | OSV ecosystem |
|--------|---------------|
| debian | `Debian:<major>` |
| ubuntu | `Ubuntu:<YY.MM>`, with `:LTS` for April releases of even years |
| alpine | `Alpine:v<major.minor>` |
| rocky | `Rocky Linux:<major>` |
| almalinux | `AlmaLinux:<major>` |
| rhel | `Red Hat` (best effort) |
| others | not checked |

Queries are deduplicated by ecosystem, name and version. Helm charts and container images are listed as unchecked, with a summary line, and are never findings.

Severity comes from the CVSS v3 vector in `severity[]` (base score computed locally), else from `database_specific.severity` or `affected[].ecosystem_specific.severity` (for example Debian urgency or GHSA levels), else `unknown`. For `--min-severity`, `unknown` ranks like medium. The default threshold is `low`.

Exit codes:

| Code | Meaning |
|------|---------|
| 0 | No active finding at or above the threshold |
| 1 | At least one active finding |
| 2 | Usage, configuration or network error |

A network error without `--offline` exits 2 and prints no partial result.

After an audit, `<timestamp>.vex.json` is written next to the audited snapshot. It is a CycloneDX 1.6 document with one `vulnerabilities[]` entry per finding: state `in_triage` for active findings, `not_affected` (detail is the reason) for suppressed ones. The `.cdx.json` snapshot is never modified.

## Ignore file

The default path is `./.infrazeug/sbom-ignore.toml` in the working directory. Override it with `--ignore-file`.

```toml
[[ignore]]
id = "CVE-2023-1234"           # OSV id or any alias
purl = "pkg:deb/debian/zlib*"  # optional glob
machine = "web-1"              # optional
reason = "not reachable"       # required
expires = "2027-01-31"         # optional, last day it applies
```

Suppressed findings are reported in their own section and do not affect the exit code. An expired entry does not suppress and prints a warning. An entry without `reason` is a configuration error (exit 2).

## Offline mode and cache

OSV answers are cached in `$XDG_CACHE_HOME/infrazeug/osv/` (fallback `$HOME/.cache/infrazeug/osv/`). Query results are keyed by ecosystem, name and version and expire after 24 hours. Vulnerability details are keyed by id and modified stamp.

`--offline` reads the cache only, ignores the 24 hour limit, and never opens a connection. Queries with no cached answer show as `unchecked (offline, no cache)`.

## MCP

`infrazeug mcp serve` exposes the store of the running playbook, read-only:

| Name | Purpose |
|------|---------|
| `sbom_query` | Tool. `pattern`, optional `machine`, optional `type` (`os`, `helm`, `image`). Searches the latest snapshots. |
| `sbom_audit` | Tool. Optional `machine`, optional `min_severity` (default `low`). Same JSON as `audit --format json`. |
| `sbom://<machine>/latest` | Resource. CycloneDX JSON of the newest snapshot. One per machine in the store. |

`sbom_audit` always runs offline. It reads only the OSV cache, never touches the network, and writes no VEX file, so run `infrazeug sbom audit` first to fill the cache. It applies the same ignore file as the CLI, relative to the server's working directory. Nothing here reads the vault.

`infrazeug mcp serve` runs in watch mode. While it builds the playbook, the SBOM tools and `sbom://` resources are missing. Once the build finishes, the proxy forwards the tools and the `sbom://` resources to the playbook process, so they appear in the lists and can be read.

## Limitations

- Container images are not scanned layer by layer. Only the reference and digest are recorded, and images are reported as unchecked.
- Helm charts have no OSV ecosystem and are unchecked.
- Probes only run read-only version commands. They find what a command prints, not what a binary was built from.
- Pull mode is not covered. Nothing collects or audits SBOMs on pull-mode machines.
- Ubuntu and Red Hat coverage in OSV is partial. Ubuntu needs the exact release label, and `Red Hat` carries advisories for only some products, so a clean result there can mean "not in OSV".
- Distros not in the table above are unchecked.
