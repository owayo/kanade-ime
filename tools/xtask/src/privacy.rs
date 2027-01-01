// SPDX-License-Identifier: MIT
//! Check the normal dependencies linked into each distribution.

use super::{Path, Result, ensure, output};
use std::{collections::BTreeSet, process::Command};

// Match whole crate names. http, http-body and gpui-pre-http-client provide
// types and interfaces, not an HTTP transport.
const TRANSPORTS: &[&str] = &[
    "reqwest",
    "hyper",
    "hyper-util",
    "ureq",
    "curl",
    "curl-sys",
    "isahc",
    "attohttpc",
    "rustls",
    "native-tls",
    "openssl",
    "openssl-sys",
    "socket2",
    "quinn",
    "h2",
    "tungstenite",
    "tokio-tungstenite",
    "async-net",
    "surf",
    "web-sys",
    "tonic",
];

pub(super) fn check(root: &Path) -> Result<()> {
    for (target, packages) in [
        ("x86_64-pc-windows-msvc", &["kanade-tip"][..]),
        // The macOS bundle also carries the program that checks its engine.
        ("aarch64-apple-darwin", &["kanade-imk", "kanade-eval"][..]),
    ] {
        let mut cargo = Command::new("cargo");
        cargo.current_dir(root).args([
            "tree",
            "--locked",
            "--target",
            target,
            "--edges",
            "normal",
            "--prefix",
            "none",
            "--format",
            "{p}",
            "--features",
            "kanade-ui/native,kanade-llm/llama",
            "-p",
            "kanade-engine",
            "-p",
            "kanade-ui",
            "-p",
            "kanade-llm",
            "-p",
            "kanade-indexer",
        ]);
        for package in packages {
            cargo.args(["-p", package]);
        }
        check_tree(target, packages, &output(&mut cargo)?)?;
    }
    Ok(())
}

fn check_tree(target: &str, packages: &[&str], tree: &str) -> Result<()> {
    let names: BTreeSet<_> = tree
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    for package in packages {
        ensure!(
            names.contains(*package),
            "missing {package} in cargo tree for {target}"
        );
    }
    let found: Vec<_> = TRANSPORTS
        .iter()
        .copied()
        .filter(|name| names.contains(name))
        .collect();
    ensure!(
        found.is_empty(),
        "network dependencies for {target}: {}",
        found.join(", ")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_transitive_transports_but_keep_http_types() {
        let tree = "kanade-tip v1\nhttp v1\nhttp-body v1\ngpui-pre-http-client v1";
        check_tree("windows", &["kanade-tip"], tree).unwrap();
        assert!(check_tree("macos", &["kanade-tip", "kanade-eval"], tree).is_err());
        for name in ["reqwest", "hyper", "ureq", "curl", "rustls", "socket2"] {
            let with_transport = format!("{tree}\n{name} v1 (*)");
            let error = check_tree("windows", &["kanade-tip"], &with_transport).unwrap_err();
            assert!(error.to_string().contains(name));
        }
    }
}
