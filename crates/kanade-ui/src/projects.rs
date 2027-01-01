//! Authenticated CLI for the running engine. Never fall back to an offline
//! edit if the outcome of a management request is unknown.
use anyhow::{Context, Result, bail, ensure};
use kanade_indexer::{
    Registry,
    management::{Edit, EditState, Listing, Operation, Reply, ScopeQuery, valid_apps},
    overrides, valid_id,
    workflow::{ApprovalRequest, Request as Job},
};
use kanade_ipc::{Manage, manage::Action};
use serde_json::Value;

const PROJECT_USAGE: &str = "usage: kanade-ui projects list | scope ID | monitor [ID on|off] |
  prepare ID DIRECTORY APP... | approve TOKEN | enable ID | disable ID | apps ID APP... |
  remove ID | index ID | readings ID [OFFSET] |
  reading ID IDENTIFIER KANA | clear-reading ID IDENTIFIER | jobs [JOB] | cancel JOB";

fn request(action: Action) -> Manage {
    Manage {
        action: action as i32,
        ..Default::default()
    }
}

fn body(action: Action, value: impl serde::Serialize) -> Result<Manage> {
    Ok(Manage {
        json: serde_json::to_string(&value)?,
        ..request(action)
    })
}

fn number(value: &str) -> Result<u64> {
    value
        .parse()
        .ok()
        .filter(|n| *n != 0)
        .context("a nonzero ID is required")
}

fn applications(apps: &[&str]) -> Result<Vec<String>> {
    let apps: Vec<String> = apps.iter().map(|app| (*app).into()).collect();
    ensure!(
        valid_apps(&apps),
        "対象アプリを1〜64件指定してください。各IDはUTF-8で256バイト以内です。空欄や制御文字は使えません。"
    );
    Ok(apps)
}

fn execute(args: &[&str], mut send: impl FnMut(Manage) -> Result<Value>) -> Result<Value> {
    // No project, application, identifier or reading is called this, and the
    // checks of an application and an identifier would let it through.
    ensure!(
        !args.iter().any(|arg| matches!(*arg, "--help" | "-h")),
        PROJECT_USAGE
    );
    let mut query = |id: &str| -> Result<ScopeQuery> {
        ensure!(valid_id(id), "invalid project ID");
        let listing: Listing = serde_json::from_value(send(request(Action::ListProjects))?)?;
        let project = listing
            .projects
            .into_iter()
            .find(|p| p.id == id)
            .context("project has not been approved")?;
        Ok(ScopeQuery {
            id: project.id,
            approval: project.approval,
            revision: listing.revision,
        })
    };
    let command = match args {
        ["list"] => request(Action::ListProjects),
        ["monitor"] => request(Action::ProjectMonitorStatus),
        ["jobs"] => request(Action::ProjectJobStatus),
        [verb @ ("jobs" | "cancel"), id] => Manage {
            job_id: number(id)?,
            ..request(if *verb == "jobs" {
                Action::ProjectJobStatus
            } else {
                Action::CancelProjectJob
            })
        },
        ["prepare", id, folder, apps @ ..] => {
            ensure!(valid_id(id), "invalid project ID");
            let apps = applications(apps)?;
            // Resolve a relative path in the caller's working directory.
            let root = std::fs::canonicalize(folder)?;
            let listing: Listing = serde_json::from_value(send(request(Action::ListProjects))?)?;
            body(
                Action::PrepareProject,
                ApprovalRequest {
                    revision: listing.revision,
                    id: (*id).into(),
                    root,
                    apps,
                },
            )?
        }
        ["approve", token] => {
            number(token)?;
            body(
                Action::StartProjectJob,
                Job::Approve {
                    token: (*token).into(),
                },
            )?
        }
        ["scope", id] => body(Action::ListProjects, query(id)?)?,
        ["index", id] => body(Action::StartProjectJob, Job::Index { query: query(id)? })?,
        ["readings", id] | ["readings", id, _] => body(
            Action::ListProjectReadings,
            overrides::Query {
                offset: args
                    .get(2)
                    .map(|offset| offset.parse())
                    .transpose()?
                    .unwrap_or(0),
                scope: query(id)?,
            },
        )?,
        ["reading", id, identifier, _] | ["clear-reading", id, identifier] => {
            let edit = overrides::Edit {
                query: query(id)?,
                identifier: (*identifier).into(),
                reading: args.get(3).map(|s| (*s).into()),
            };
            ensure!(edit.valid(), "invalid identifier or kana reading");
            body(Action::StartProjectJob, Job::Reading { edit })?
        }
        [verb, id, rest @ ..] => {
            let operation = match (*verb, rest) {
                ("enable" | "disable", []) => Operation::SetEnabled {
                    enabled: *verb == "enable",
                },
                ("apps", apps) => Operation::SetApps {
                    apps: applications(apps)?,
                },
                ("remove", []) => Operation::Revoke,
                ("monitor", [value @ ("on" | "off")]) => Operation::SetMonitoring {
                    enabled: *value == "on",
                },
                _ => bail!(PROJECT_USAGE),
            };
            let scope = query(id)?;
            let edit = Edit {
                revision: scope.revision,
                id: scope.id,
                approval: scope.approval,
                operation,
            };
            let value = send(body(Action::EditProject, edit)?)?;
            let reply: Reply = serde_json::from_value(value)?;
            ensure!(
                reply.result == EditState::Applied,
                "project edit failed: {:?}",
                reply.result
            );
            return Ok(serde_json::to_value(reply)?);
        }
        _ => bail!(PROJECT_USAGE),
    };
    send(command)
}

/// Fails for an engine that cannot read the approvals, and says which file it
/// is. The engine may run with another data directory than this program.
pub fn readable(reply: Value) -> Result<Value> {
    ensure!(
        reply["reason"] != "approvals_unreadable",
        Registry::repair_advice(reply["file"].as_str().unwrap_or("registry.json"))
    );
    Ok(reply)
}

pub fn run(args: &[String]) -> Result<()> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let result = execute(&args, |request| readable(kanade_ui::manage(request)?))?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listing() -> Value {
        json!({"revision":17,"projects":[{"id":"sample","approval":23,"enabled":true,
            "root":"sample","apps":1,"readings":1,"monitoring":false}]})
    }

    #[test]
    fn invalid_commands_do_not_write_or_submit_a_job() {
        let long = "a".repeat(kanade_ipc::MAX_APP_BYTES + 1);
        for args in [
            &["prepare", "sample", ".", &long][..],
            &["cancel", "0"],
            &["approve", "invalid"],
            &["index", "sample", "extra"],
            &["monitor", "sample", "yes"],
            &["apps", "sample"],
            &["remove", "sample", "extra"],
            &["reading", "sample", "Name", "not-kana"],
            &["index", "missing"],
        ] {
            assert!(
                execute(args, |r| {
                    assert_eq!(r.action, Action::ListProjects as i32);
                    Ok(listing())
                })
                .is_err()
            );
        }
    }

    /// An application, an identifier and a folder are free text, so the flag
    /// would pass their checks. The engine is asked for nothing, not even for
    /// the list that an edit reads first.
    #[test]
    fn help_is_never_taken_for_a_value() {
        let mut ran = vec![];
        for help in ["--help", "-h"] {
            for args in [
                &["apps", "sample", help][..],
                &["apps", "sample", "editor", help],
                &["apps", help, "editor"],
                &["reading", "sample", help, "ネーム"],
                &["reading", "sample", "Name", help],
                &["clear-reading", "sample", help],
                &["prepare", "sample", ".", help],
                &["prepare", "sample", help, "editor"],
                &["enable", "sample", help],
                &["disable", "sample", help],
                &["remove", "sample", help],
                &["monitor", help],
                &["monitor", "sample", help],
                &["index", "sample", help],
                &["readings", "sample", help],
                &["scope", help],
                &["approve", help],
                &["cancel", help],
                &["jobs", help],
                &["list", help],
                &[help],
            ] {
                let mut sent = false;
                let result = execute(args, |request| {
                    sent = true;
                    Ok(match request.action() {
                        Action::ListProjects => listing(),
                        _ => json!({"result":"applied","listing":null,
                            "cleanup_complete":true,"reloaded":true}),
                    })
                });
                let usage = result.is_err_and(|error| error.to_string() == PROJECT_USAGE);
                if sent || !usage {
                    ran.push(args.join(" "));
                }
            }
        }
        assert!(ran.is_empty(), "{ran:#?}");
    }

    #[test]
    fn approval_requires_a_separate_explicit_submission() {
        let plan = execute(&["prepare", "sample", ".", "editor"], |r| {
            if r.action == Action::ListProjects as i32 {
                return Ok(listing());
            }
            assert_eq!(r.action, Action::PrepareProject as i32);
            let approval: ApprovalRequest = serde_json::from_str(&r.json)?;
            assert_eq!(approval.revision, 17);
            assert!(approval.root.is_absolute());
            assert_eq!(approval.apps, ["editor"]);
            Ok(json!({"token":"41"}))
        })
        .unwrap();
        execute(&["approve", plan["token"].as_str().unwrap()], |r| {
            assert_eq!(r.action, Action::StartProjectJob as i32);
            assert_eq!(
                serde_json::from_str::<Value>(&r.json)?,
                json!({"kind":"approve","token":"41"})
            );
            Ok(Value::Null)
        })
        .unwrap();
    }

    #[test]
    fn commands_bind_the_approval_and_do_not_retry_an_uncertain_write() {
        for (args, action, scope) in [
            (&["index", "sample"][..], Action::StartProjectJob, "/query"),
            (
                &["reading", "sample", "Name", "ネーム"],
                Action::StartProjectJob,
                "/edit/query",
            ),
            (
                &["clear-reading", "sample", "Name"],
                Action::StartProjectJob,
                "/edit/query",
            ),
            (
                &["readings", "sample", "50"],
                Action::ListProjectReadings,
                "/scope",
            ),
            (&["scope", "sample"], Action::ListProjects, ""),
            (&["monitor", "sample", "on"], Action::EditProject, ""),
        ] {
            let mut sent = 0;
            let result = execute(args, |r| {
                if r.action == Action::ListProjects as i32 && r.json.is_empty() {
                    return Ok(listing());
                }
                sent += 1;
                assert_eq!(r.action, action as i32);
                let data: Value = serde_json::from_str(&r.json)?;
                let query = data.pointer(scope).unwrap();
                assert_eq!(query["revision"], 17);
                assert_eq!(query["approval"], 23);
                assert_eq!(query["id"], "sample");
                bail!("lost reply")
            });
            assert!(result.is_err());
            assert_eq!(sent, 1);
        }
    }

    #[test]
    fn edits_distinguish_stale_requests_from_saved_changes_awaiting_reload() {
        for (args, operation) in [
            (
                &["monitor", "sample", "on"][..],
                json!({"kind":"set_monitoring","enabled":true}),
            ),
            (
                &["monitor", "sample", "off"],
                json!({"kind":"set_monitoring","enabled":false}),
            ),
            (
                &["enable", "sample"],
                json!({"kind":"set_enabled","enabled":true}),
            ),
            (
                &["disable", "sample"],
                json!({"kind":"set_enabled","enabled":false}),
            ),
            (
                &["apps", "sample", "editor"],
                json!({"kind":"set_apps","apps":["editor"]}),
            ),
            (&["remove", "sample"], json!({"kind":"revoke"})),
        ] {
            for state in ["stale", "applied"] {
                let result = execute(args, |r| {
                    if r.action == Action::ListProjects as i32 {
                        return Ok(listing());
                    }
                    assert_eq!(r.action, Action::EditProject as i32);
                    let edit: Value = serde_json::from_str(&r.json)?;
                    assert_eq!(edit["operation"], operation);
                    Ok(
                        json!({"result":state,"listing":null,"cleanup_complete":false,"reloaded":false}),
                    )
                });
                if state == "stale" {
                    assert!(result.is_err());
                } else {
                    let saved = result.unwrap();
                    assert_eq!(saved["reloaded"], false);
                    assert_eq!(saved["cleanup_complete"], false);
                }
            }
        }
    }

    #[test]
    fn monitoring_and_job_control_use_the_running_engine() {
        for (args, action, id) in [
            (&["monitor"][..], Action::ProjectMonitorStatus, 0),
            (&["jobs"], Action::ProjectJobStatus, 0),
            (&["jobs", "9"], Action::ProjectJobStatus, 9),
            (&["cancel", "9"], Action::CancelProjectJob, 9),
        ] {
            let reply = execute(args, |r| {
                assert_eq!((r.action, r.job_id), (action as i32, id));
                Ok(json!({"received":true}))
            })
            .unwrap();
            assert_eq!(reply["received"], true);
        }
    }

    #[test]
    fn approvals_the_engine_cannot_read_are_named_and_not_taken_for_none() {
        let unreadable = json!({"reason":"approvals_unreadable","file":"example/registry.json"});
        for args in [
            &["list"][..],
            &["scope", "sample"],
            &["index", "sample"],
            &["remove", "sample"],
            &["prepare", "sample", ".", "editor"],
        ] {
            let error = execute(args, |r| {
                assert_eq!(r.action, Action::ListProjects as i32);
                readable(unreadable.clone())
            })
            .unwrap_err();
            let text = error.to_string();
            assert!(text.contains("example/registry.json"), "{text}");
            assert!(text.contains("approve the projects again"));
        }
        // Other answers pass, whatever their form.
        for reply in [listing(), json!([]), json!([{"reason":"syntax_errors"}])] {
            assert_eq!(readable(reply.clone()).unwrap(), reply);
        }
    }
}
