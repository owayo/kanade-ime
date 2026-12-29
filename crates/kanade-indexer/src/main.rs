use anyhow::{Context, Result, bail, ensure};
use kanade_indexer::{
    Project, Registry,
    management::{self, Edit, Operation, ScopeQuery},
    overrides, valid_id, workflow,
};
use std::path::PathBuf;
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let data = PathBuf::from(
        std::env::var_os("KANADE_DATA_DIR")
            .context("set KANADE_DATA_DIR to the application data directory")?,
    )
    .join("kanade/projects");
    let mut registry = Registry::load(&data)?;
    if args.first().map(String::as_str) == Some("list") {
        ensure!(args.len() == 1, "list accepts no arguments");
        let projects: Vec<_> = registry.projects.iter().map(|p| serde_json::json!({
            "id":p.id, "root":p.root, "apps":p.apps, "enabled":p.enabled, "monitoring":p.monitoring, "readings":p.readings
        })).collect();
        println!("{}", serde_json::to_string_pretty(&projects)?);
        return Ok(());
    }
    let id = args
        .get(1)
        .context("usage: kanade-indexer list | approve|index|watch|monitor|remove|enable|disable|apps|reading|clear-reading ID [ARGS...]")?;
    ensure!(valid_id(id), "invalid project ID");
    match args.first().map(String::as_str) {
        Some("approve") => {
            ensure!(
                registry.can_approve(&data, id)?,
                "project already exists or limit reached"
            );
            let root =
                PathBuf::from(args.get(2).context("project folder required")?).canonicalize()?;
            ensure!(root.is_dir(), "project root must be a directory");
            let apps = args.get(3..).context("application IDs required")?.to_vec();
            validate_apps(&apps)?;
            registry.projects.push(Project {
                id: id.clone(),
                approval: u64::try_from(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?
                        .as_nanos(),
                )?
                .max(
                    registry
                        .projects
                        .iter()
                        .map(|p| p.approval)
                        .max()
                        .unwrap_or(0)
                        .checked_add(1)
                        .context("approval exhausted")?,
                ),
                monitoring: false,
                directory_binding: Some(kanade_indexer::directory_binding(&root)?),
                root,
                apps,
                enabled: true,
                readings: Default::default(),
            });
            registry.save(&data)?;
            println!("project approved");
        }
        Some("index") => {
            let binary = std::env::var_os("KANADE_ASTRO_SIGHT")
                .map(PathBuf::from)
                .unwrap_or_else(|| "astro-sight".into());
            let changed = args.get(2..).filter(|a| !a.is_empty()).map(|a| a.to_vec());
            println!(
                "indexed {} terms",
                workflow::index_once(&data, &scope(&registry, id)?, &binary, changed)?
            );
        }
        Some("watch") => {
            ensure!(args.len() == 2, "watch accepts one approved project ID");
            let binary = std::env::var_os("KANADE_ASTRO_SIGHT")
                .map(PathBuf::from)
                .unwrap_or_else(|| "astro-sight".into());
            kanade_indexer::watch::run(&data, id, &binary)?;
        }
        Some("remove") => {
            ensure!(args.len() == 2, "remove accepts one approved project ID");
            kanade_indexer::remove_project(&data, id)?;
            println!("project removed");
        }
        Some("monitor") => {
            let query = scope(&registry, id)?;
            let listing = match &args[2..] {
                [] => management::Listing::from(&registry),
                [value] if value == "status" => management::Listing::from(&registry),
                [value] if matches!(value.as_str(), "on" | "off") => {
                    let enabled = value == "on";
                    ensure!(
                        !enabled || !cfg!(windows),
                        "automatic monitoring is unavailable on Windows"
                    );
                    let edit = Edit {
                        id: query.id,
                        approval: query.approval,
                        revision: query.revision,
                        operation: Operation::SetMonitoring { enabled },
                    };
                    management::apply(&data, edit)?.listing
                }
                _ => bail!("usage: kanade-indexer monitor ID [on|off|status]"),
            };
            let saved = listing
                .projects
                .iter()
                .find(|p| &p.id == id)
                .context("project has not been approved")?;
            println!(
                "{}",
                serde_json::json!({
                    "id": id, "enabled": saved.enabled, "monitoring": saved.monitoring,
                    "supported": !cfg!(windows),
                })
            );
        }
        Some("reading" | "clear-reading") => {
            let set = args[0] == "reading";
            ensure!(
                args.len() == if set { 4 } else { 3 },
                "usage: reading ID IDENTIFIER KANA | clear-reading ID IDENTIFIER"
            );
            workflow::save_reading(
                &data,
                overrides::Edit {
                    query: scope(&registry, id)?,
                    identifier: args[2].clone(),
                    reading: args.get(3).cloned(),
                },
            )?;
            println!("reading override updated; index again or keep watch running to apply it");
        }
        Some("enable" | "disable" | "apps") => {
            let project = registry
                .projects
                .iter_mut()
                .find(|p| &p.id == id)
                .context("project has not been approved")?;
            let operation = args[0].as_str();
            match operation {
                "enable" | "disable" => {
                    ensure!(
                        args.len() == 2,
                        "enable/disable accepts one approved project ID"
                    );
                    project.enabled = operation == "enable";
                }
                "apps" => {
                    let apps = args.get(2..).context("application IDs required")?;
                    validate_apps(apps)?;
                    project.apps = apps.to_vec();
                }
                _ => unreachable!(),
            }
            registry.save(&data)?;
            println!("project settings updated");
        }
        _ => bail!("unknown project operation"),
    }
    Ok(())
}
fn scope(registry: &Registry, id: &str) -> Result<ScopeQuery> {
    let project = registry
        .projects
        .iter()
        .find(|p| p.id == id)
        .context("project has not been approved")?;
    Ok(ScopeQuery {
        revision: registry.revision,
        id: id.into(),
        approval: project.approval,
    })
}

fn validate_apps(apps: &[String]) -> Result<()> {
    ensure!(
        kanade_indexer::management::valid_apps(apps),
        "provide 1 to 64 nonblank application IDs of at most {} UTF-8 bytes each, without control characters",
        kanade_indexer::management::MAX_APP_BYTES
    );
    Ok(())
}
