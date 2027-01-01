use anyhow::{Result, anyhow, bail};
use kanade_ipc::{Manage, manage::Action};
use kanade_ui::user_dictionary::{Job, Stage};
use serde::Deserialize;
use std::io::Read;

fn json(path: &str) -> Result<String> {
    let mut bytes = vec![];
    std::fs::File::open(path)?
        .take(65537)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        bail!("dictionary request exceeds its limit");
    }
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid dictionary request JSON"))?;
    if !value.is_object() {
        bail!("dictionary request must be an object");
    }
    Ok(serde_json::to_string(&value)?)
}
fn id(value: &str) -> Result<u64> {
    value
        .parse()
        .ok()
        .filter(|id| *id != 0)
        .ok_or_else(|| anyhow!("a nonzero ID is required"))
}
pub fn run(args: &[String]) -> Result<()> {
    let parts: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = execute(&parts, kanade_ui::manage)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

fn execute(
    args: &[&str],
    manage: impl FnOnce(Manage) -> Result<serde_json::Value>,
) -> Result<serde_json::Value> {
    let request = match args {
        [] | ["list"] => Manage {
            action: Action::ListMozcDictionary as i32,
            ..Default::default()
        },
        ["list", offset] => Manage {
            action: Action::ListMozcDictionary as i32,
            offset: offset
                .parse()
                .map_err(|_| anyhow!("invalid dictionary page offset"))?,
            ..Default::default()
        },
        ["edit", path] => Manage {
            action: Action::EditMozcDictionary as i32,
            json: json(path)?,
            ..Default::default()
        },
        ["status"] => Manage {
            action: Action::DictionaryJobStatus as i32,
            ..Default::default()
        },
        ["status", job] => Manage {
            action: Action::DictionaryJobStatus as i32,
            job_id: id(job)?,
            ..Default::default()
        },
        ["cancel", job] => Manage {
            action: Action::CancelDictionaryJob as i32,
            job_id: id(job)?,
            ..Default::default()
        },
        ["promote", record, path] => Manage {
            action: Action::PromoteLearning as i32,
            record_id: id(record)?,
            json: json(path)?,
            ..Default::default()
        },
        _ => bail!(
            "usage: kanade-ui dictionary [list [OFFSET]|edit FILE|status [JOB_ID]|cancel JOB_ID|promote RECORD_ID FILE]"
        ),
    };
    let cancellation = (request.action() == Action::CancelDictionaryJob).then_some(request.job_id);
    let result = manage(request)?;
    if let Some(job_id) = cancellation {
        check_cancellation(job_id, &result)?;
    }
    Ok(result)
}

fn check_cancellation(job_id: u64, reply: &serde_json::Value) -> Result<()> {
    let job =
        Job::deserialize(reply).map_err(|_| anyhow!("invalid dictionary cancellation response"))?;
    if job.id.parse() != Ok(job_id) {
        bail!("dictionary cancellation response has the wrong job ID");
    }
    if job.saved_revision.is_some() || matches!(job.state, Stage::Ready | Stage::Loading) {
        bail!("cannot cancel dictionary job: the changes were already saved");
    }
    match job.state {
        Stage::Cancelled => Ok(()),
        Stage::Queued | Stage::Preparing | Stage::WaitingForIdle
            if job.reason.as_deref() == Some("cancellation_requested") =>
        {
            Ok(())
        }
        _ => bail!("the engine did not confirm dictionary job cancellation"),
    }
}

#[test]
fn cancellation_reports_saved_edits_even_if_reloading_failed() {
    use serde_json::json;
    for state in ["ready", "loading", "failed"] {
        let saved = json!({"id":"7", "state":state, "saved_revision":"new"});
        let error = execute(&["cancel", "7"], |_| Ok(saved)).unwrap_err();
        assert!(error.to_string().contains("already saved"));
    }
    let ready = json!({"id":"7", "state":"ready"});
    let error = execute(&["cancel", "7"], |_| Ok(ready.clone())).unwrap_err();
    assert!(error.to_string().contains("already saved"));
    let status = json!([ready]);
    assert_eq!(
        execute(&["status", "7"], |_| Ok(status.clone())).unwrap(),
        status
    );
}

#[test]
fn cancellation_requires_confirmation_for_the_requested_job() {
    use serde_json::json;
    for reply in [
        json!({"id":"7", "state":"waiting_for_idle", "reason":"cancellation_requested"}),
        json!({"id":"7", "state":"cancelled"}),
        // The wait ended just before the request. Nothing was saved either.
        json!({"id":"7", "state":"cancelled", "reason":"wait_expired"}),
    ] {
        execute(&["cancel", "7"], |request| {
            assert_eq!(request.action(), Action::CancelDictionaryJob);
            assert_eq!(request.job_id, 7);
            Ok(reply)
        })
        .unwrap();
    }
    for reply in [
        json!({"id":"7", "state":"failed"}),
        json!({"id":"7", "state":"waiting_for_idle"}),
        json!({"id":"8", "state":"cancelled"}),
        json!({}),
    ] {
        assert!(execute(&["cancel", "7"], |_| Ok(reply)).is_err());
    }
}
