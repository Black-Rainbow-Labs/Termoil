//! Unit tests for telemetry: names, permission, the clock, the payload limits and the spool. None of them
//! touch the process wide switch, so they run in parallel with the rest of the crate.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::activity::{ACTIVE_FOR, Activity, LONGEST_QUIET};
use super::payload::{self, Context, MOST_EVENTS, MOST_REQUESTS_AT_ONCE};
use super::sender::{claim_the_leftovers, still_wanted};
use super::*;

/// A scratch folder for one test, removed when it ends.
struct Scratch(std::path::PathBuf);

impl Scratch {
    /// A new empty folder named after the test.
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("termoil-telemetry-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    /// Removes the folder.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_name_with_a_path_or_spaces_is_never_sent() {
    assert_eq!(clean_name("new-tab"), "new-tab");
    assert_eq!(clean_name("C:\\Users\\jason"), "");
    assert_eq!(clean_name("/home/jason"), "");
    assert_eq!(clean_name("rm -rf"), "");
    assert_eq!(clean_name(&"a".repeat(150)).len(), 100);
}

#[test]
fn shells_are_sent_by_kind_and_anything_else_is_other() {
    use crate::shell_integration::detect;
    assert_eq!(shell_name(detect(r"C:\Program Files\PowerShell\7\pwsh.exe")), "pwsh");
    assert_eq!(shell_name(detect("/bin/bash")), "bash");
    assert_eq!(shell_name(detect(r"C:\secret\project\tool.exe")), "other");
}

#[test]
fn the_environment_and_the_mode_decide_whether_a_process_may_send() {
    assert_eq!(Permission::for_the_binary(false, false, false, None), Permission::Allowed);
    assert_eq!(Permission::for_the_binary(true, false, false, None), Permission::Headless);
    assert_eq!(Permission::for_the_binary(false, true, false, None), Permission::Benchmark);
    assert_eq!(Permission::for_the_binary(true, false, false, Some("on")), Permission::Allowed);
    assert_eq!(Permission::for_the_binary(false, false, false, Some("OFF")), Permission::Environment);
    assert_eq!(Permission::for_the_binary(true, true, false, Some("debug")), Permission::Allowed);
}

/// TDD section 7, test 12 (task-3117): a process cargo started sends nothing unless `TERMOIL_TELEMETRY`
/// asks for it, and `off` wins over everything.
#[test]
fn a_process_cargo_started_sends_nothing_unless_the_environment_asks() {
    assert_eq!(Permission::for_the_binary(false, false, true, None), Permission::Cargo);
    assert_eq!(Permission::for_the_binary(true, true, true, None), Permission::Cargo);
    assert_eq!(Permission::for_the_binary(false, false, true, Some("on")), Permission::Allowed);
    assert_eq!(Permission::for_the_binary(false, false, true, Some("off")), Permission::Environment);
    // This test itself runs under `cargo test`.
    assert!(started_by_cargo());
}

#[test]
fn a_bundled_theme_is_sent_by_its_name_and_any_other_as_other() {
    assert_eq!(
        theme_name(crate::config::DEFAULT_THEME),
        crate::config::DEFAULT_THEME.to_ascii_lowercase().replace(' ', "-")
    );
    assert!(!theme_name(crate::config::DEFAULT_THEME).is_empty());
    assert_eq!(theme_name("My Secret Theme"), "other");
    assert_eq!(theme_name(""), "other");
}

#[test]
fn launch_kinds() {
    assert_eq!(launch_kind(false, false), "plain");
    assert_eq!(launch_kind(true, false), "folder");
    assert_eq!(launch_kind(true, true), "command");
}

#[test]
fn active_time_is_focused_time_within_a_minute_of_input() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut clock = Activity::new(t0);
    clock.focus(true, at(0));
    clock.input(at(10));
    clock.input(at(20));
    // Ten seconds between the two inputs, then a minute after the last one; nothing after that.
    let (open, focused, active) = clock.totals(at(200));
    assert_eq!(open, Duration::from_secs(200));
    assert_eq!(focused, Duration::from_secs(200));
    assert_eq!(active, Duration::from_secs(10) + ACTIVE_FOR);
}

#[test]
fn nothing_is_active_or_focused_while_no_window_has_the_focus() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut clock = Activity::new(t0);
    clock.input(at(5));
    clock.focus(true, at(10));
    clock.input(at(10));
    clock.focus(false, at(30));
    clock.input(at(40));
    let (_, focused, active) = clock.totals(at(500));
    assert_eq!(focused, Duration::from_secs(20));
    assert_eq!(active, Duration::from_secs(20));
}

#[test]
fn a_long_quiet_stretch_counts_at_most_thirty_minutes_of_focus() {
    let t0 = Instant::now();
    let mut clock = Activity::new(t0);
    clock.focus(true, t0);
    let (_, focused, _) = clock.totals(t0 + Duration::from_secs(10 * 60 * 60));
    assert_eq!(focused, LONGEST_QUIET);
}

#[test]
fn engagement_is_reset_by_each_request() {
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut clock = Activity::new(t0);
    clock.focus(true, at(0));
    clock.input(at(0));
    assert_eq!(clock.take_engagement(at(30)), Duration::from_secs(30));
    assert_eq!(clock.take_engagement(at(100)), Duration::from_secs(30));
    assert_eq!(clock.take_engagement(at(200)), Duration::ZERO);
    let (_, _, active) = clock.totals(at(200));
    assert_eq!(active, ACTIVE_FOR);
}

/// A context for the payload tests.
fn context() -> Context {
    Context { client_id: "ab".repeat(16), session_id: 42, version: "1.2.3".into(), debug: false }
}

#[test]
fn a_request_carries_at_most_twenty_five_events_and_at_most_four_requests_go_at_once() {
    let events: Vec<Value> = (0..200).map(|n| payload::event("feature", json!({ "uses": n }))).collect();
    let bodies = payload::bodies(&context(), events, 7);
    assert_eq!(bodies.len(), MOST_REQUESTS_AT_ONCE);
    for body in &bodies {
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["events"].as_array().unwrap().len(), MOST_EVENTS);
        assert_eq!(v["client_id"].as_str(), Some("abababababababababababababababab"));
        assert_eq!(v["timestamp_micros"].as_u64(), Some(7));
        assert_eq!(v["events"][0]["params"]["session_id"].as_str(), Some("42"));
        assert_eq!(v["events"][0]["params"]["engagement_time_msec"].as_u64(), Some(1));
        assert!(v["events"][0]["params"].get("debug_mode").is_none());
    }
}

#[test]
fn names_and_values_are_cut_to_ga4_limits() {
    let long = "x".repeat(300);
    let e = payload::event(&long, json!({ long.clone(): long.clone() }));
    assert_eq!(e["name"].as_str().unwrap().len(), 40);
    let (key, value) = e["params"].as_object().unwrap().iter().next().unwrap();
    assert_eq!((key.len(), value.as_str().unwrap().len()), (40, 100));
}

#[test]
fn features_go_most_used_first_and_what_does_not_fit_waits() {
    let mut tally = BTreeMap::new();
    for n in 0..30u32 {
        tally.insert((Category::Action, format!("a{n}")), Count { uses: n + 1, errors: 0 });
    }
    let (rows, left) = payload::feature_rows(tally, 10);
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0]["params"]["feature"].as_str(), Some("a29"));
    assert_eq!(rows[0]["params"]["uses"].as_u64(), Some(30));
    assert_eq!(rows[0]["params"]["errors"].as_u64(), Some(0));
    assert_eq!(left.len(), 20);
    assert!(left.contains_key(&(Category::Action, "a0".to_string())));
}

#[test]
fn debug_mode_is_marked_on_every_event() {
    let mut ctx = context();
    ctx.debug = true;
    let body = payload::bodies(&ctx, vec![payload::heartbeat(1500)], 1).remove(0);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["events"][0]["params"]["debug_mode"].as_u64(), Some(1));
    assert_eq!(v["events"][0]["params"]["engagement_time_msec"].as_u64(), Some(1500));
}

#[test]
fn the_spool_drops_what_ga4_would_refuse_and_keeps_the_newest_two_hundred() {
    let now = 100 * 60 * 60 * 1_000_000u64;
    let line = |at: u64| format!("{{\"timestamp_micros\":{at}}}");
    let mut lines = vec![line(now - 73 * 60 * 60 * 1_000_000), "not json".to_string()];
    lines.extend((0..250).map(|n| line(now - n)));
    let kept = still_wanted(lines, now);
    assert_eq!(kept.len(), 200);
    assert_eq!(kept[0], line(now - 50));
}

#[test]
fn a_starting_process_claims_the_spool_and_files_of_processes_that_have_gone() {
    let scratch = Scratch::new("claim");
    let dir = &scratch.0;
    std::fs::write(dir.join("spool.jsonl"), "{}\n").unwrap();
    // A process id that is not running, and this process's own, which is never claimed.
    std::fs::write(dir.join("sending-4294967294-0.jsonl"), "{}\n").unwrap();
    let own = format!("sending-{}-0.jsonl", std::process::id());
    std::fs::write(dir.join(&own), "{}\n").unwrap();
    std::fs::write(dir.join("id.txt"), "x").unwrap();
    let claimed = claim_the_leftovers(dir, std::process::id());
    assert_eq!(claimed.len(), 2, "{claimed:?}");
    assert!(!dir.join("spool.jsonl").exists());
    assert!(dir.join(&own).exists() && dir.join("id.txt").exists());
}

#[test]
fn the_client_id_is_random_hex_kept_between_starts() {
    let scratch = Scratch::new("id");
    let (id, first) = client_id(&scratch.0);
    assert!(first && id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(client_id(&scratch.0), (id, false));
}

#[test]
fn a_new_crash_report_is_noticed_once() {
    let scratch = Scratch::new("crash");
    let crashes = scratch.0.join("crashes");
    std::fs::create_dir_all(&crashes).unwrap();
    assert!(!crashed_since_last_start(&crashes, &scratch.0));
    std::fs::write(crashes.join("crash-1.txt"), "boom").unwrap();
    assert!(crashed_since_last_start(&crashes, &scratch.0));
    assert!(!crashed_since_last_start(&crashes, &scratch.0));
}

#[test]
fn the_body_is_posted_through_curl() {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mp/collect", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            if header.trim().is_empty() {
                break;
            }
            if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).unwrap();
        stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").unwrap();
        String::from_utf8(body).unwrap()
    });
    crate::update::fetch::post_json(&url, "{\"a\":1}", Duration::from_secs(10)).unwrap();
    assert_eq!(server.join().unwrap(), "{\"a\":1}");
}

#[test]
fn defaults_are_on_every_twenty_minutes() {
    let config = crate::config::Config::default();
    assert!(config.telemetry.enabled);
    assert_eq!(config.telemetry.interval(), Duration::from_secs(20 * 60));
}

// Telemetry contract v2 (task-3117, TDD task-3085 section 7, tests 9 to 11).

/// This repository's copy of the ai-service contract.
const CONTRACT: &str = include_str!("../../../../docs/telemetry-contract-v2.json");

/// An opening as a crashed, week old installation would send it.
fn opening_after_a_crash() -> Opening {
    Opening {
        launch: "plain",
        renderer: "auto",
        theme: "other".into(),
        channel: "nightly",
        first_run: false,
        install_age: age_bucket(8),
        crash: Some(crashes::Crash {
            kind: "panic",
            location: Some("crates/termoil-render/src/gpu.rs:575".into()),
            last: Some(breadcrumb::Breadcrumb {
                feature: "split-right".into(),
                category: "action".into(),
                panel: "palette".into(),
            }),
        }),
    }
}

/// One of every event Termoil sends, built by the same functions the sender uses.
fn every_event() -> Vec<Value> {
    let mut tally = BTreeMap::new();
    tally.insert((Category::Action, "new-tab".to_string()), Count { uses: 3, errors: 1 });
    let mut failures = BTreeMap::new();
    failures.insert((Category::Action, "new-tab".to_string(), error_kind("new-tab", &failed())), 1);
    let opening = opening_after_a_crash();
    let mut events = vec![
        payload::app_open(&opening),
        payload::app_crash(opening.crash.as_ref().unwrap()),
        payload::heartbeat(1500),
        payload::app_close((60, 50, 40), Peaks { windows: 1, tabs: 2, panes: 3 }),
    ];
    events.extend(payload::feature_rows(tally, 10).0);
    events.extend(payload::failure_rows(failures, 10).0);
    events
}

/// An action failure, as a shell that would not start returns it.
fn failed() -> termoil_protocol::ActionError {
    termoil_protocol::ActionError::Failed("could not start the shell: C:\\secret\\path".into())
}

/// Every problem with one event's parameters against the contract's rules for it.
fn contract_problems(contract: &Value, name: &str, params: &Value) -> Vec<String> {
    let mut problems = Vec::new();
    let rules = contract["commonParameters"].as_object().unwrap().iter();
    let own = contract["events"][name]["parameters"].as_object().cloned().unwrap_or_default();
    if contract["events"].get(name).is_none() {
        problems.push(format!("{name} is not an event in the contract"));
    }
    for (param, rule) in rules.chain(own.iter()) {
        let value = &params[param];
        if value.is_null() {
            if rule["required"].as_bool() == Some(true) {
                problems.push(format!("{name}.{param} is missing"));
            }
            continue;
        }
        if let Some(allowed) = rule["values"].as_array()
            && !allowed.contains(value)
        {
            problems.push(format!("{name}.{param} = {value} is not one of {allowed:?}"));
        }
        if rule["type"].as_str() == Some("integer") {
            match value.as_i64() {
                Some(n) if n >= rule["minimum"].as_i64().unwrap_or(i64::MIN) => {}
                _ => problems.push(format!("{name}.{param} = {value} is not an integer at its minimum")),
            }
        }
    }
    problems
}

/// TDD section 7, test 9: the body of every event Termoil sends carries the common parameters with allowed
/// values and meets the contract's rules for its own parameters.
#[test]
fn every_event_body_follows_telemetry_contract_v2() {
    let contract: Value = serde_json::from_str(CONTRACT).unwrap();
    assert_eq!(contract["schema"].as_u64(), Some(2));
    let names: Vec<String> = every_event().iter().map(|e| e["name"].as_str().unwrap().to_owned()).collect();
    for want in ["app_open", "app_crash", "app_heartbeat", "app_close", "feature", "feature_error"] {
        assert!(names.iter().any(|n| n == want), "no {want} built: {names:?}");
    }
    let bodies = payload::bodies(&context(), every_event(), 7);
    assert_eq!(bodies.len(), 1);
    let body: Value = serde_json::from_str(&bodies[0]).unwrap();
    for field in contract["existingFields"]["request"].as_array().unwrap() {
        assert!(body.get(field.as_str().unwrap()).is_some(), "the body has no {field}");
    }
    for property in contract["existingFields"]["userProperties"].as_array().unwrap() {
        assert!(body["user_properties"].get(property.as_str().unwrap()).is_some(), "no user property {property}");
    }
    let mut problems = Vec::new();
    for e in body["events"].as_array().unwrap() {
        let name = e["name"].as_str().unwrap();
        for field in contract["existingFields"]["event"].as_array().unwrap() {
            if e["params"].get(field.as_str().unwrap()).is_none() {
                problems.push(format!("{name} has no {field}"));
            }
        }
        assert!(e["params"].as_object().unwrap().len() <= payload::MOST_PARAMS, "{name} has too many parameters");
        problems.extend(contract_problems(&contract, name, &e["params"]));
    }
    assert!(problems.is_empty(), "{problems:#?}");
    assert_eq!(body["events"][0]["params"]["app"].as_str(), Some("termoil"));
    assert_eq!(body["events"][0]["params"]["format"].as_str(), Some("standalone"));
    assert!(!bodies[0].contains("secret"), "an error message was sent: {}", bodies[0]);
}

/// The fixed lists in code agree with the contract: every error kind and every `install_age` is allowed.
#[test]
fn the_fixed_lists_in_code_are_the_contracts() {
    let contract: Value = serde_json::from_str(CONTRACT).unwrap();
    let kinds = contract["events"]["feature_error"]["parameters"]["kind"]["values"].as_array().unwrap();
    assert_eq!(kinds.len(), ERROR_KINDS.len());
    for kind in ERROR_KINDS {
        assert!(kinds.contains(&json!(kind)), "{kind} is not in the contract");
    }
    let ages = contract["events"]["app_open"]["parameters"]["install_age"]["values"].as_array().unwrap();
    for days in [0, 1, 6, 7, 29, 30, 4000] {
        assert!(ages.contains(&json!(age_bucket(days))), "{days} days");
    }
    assert!(
        contract["commonParameters"]["platform"]["values"].as_array().unwrap().contains(&json!(payload::platform()))
    );
    assert!(contract["commonParameters"]["app"]["values"].as_array().unwrap().contains(&json!(APP)));
    assert!(contract["commonParameters"]["format"]["values"].as_array().unwrap().contains(&json!(FORMAT)));
}

#[test]
fn install_age_counts_days_since_the_client_id_was_made() {
    let scratch = Scratch::new("age");
    let (_, first) = client_id(&scratch.0);
    assert!(first);
    let now = std::time::SystemTime::now();
    assert_eq!(install_age(&scratch.0, now), "d0");
    assert_eq!(install_age(&scratch.0, now + Duration::from_secs(3 * 86_400)), "d1_6");
    assert_eq!(install_age(&scratch.0, now + Duration::from_secs(10 * 86_400)), "d7_29");
    assert_eq!(install_age(&scratch.0, now + Duration::from_secs(45 * 86_400)), "d30_plus");
}

/// TDD section 7, test 10: the breadcrumb a crashed process wrote becomes `last_feature`, `last_category`
/// and `last_panel` of the `app_crash` the next start sends.
#[test]
fn the_start_after_a_crash_sends_the_breadcrumb_in_app_crash() {
    let scratch = Scratch::new("breadcrumb");
    let crashes = scratch.0.join("crashes");
    std::fs::create_dir_all(&crashes).unwrap();
    assert!(!crashed_since_last_start(&crashes, &scratch.0));
    let crumb =
        breadcrumb::Breadcrumb { feature: "split-right".into(), category: "action".into(), panel: "palette".into() };
    breadcrumb::write(&scratch.0, &crumb);
    std::fs::write(crashes.join("crash-1.txt"), "boom").unwrap();
    // The next start.
    assert!(crashed_since_last_start(&crashes, &scratch.0));
    let last = breadcrumb::read(&scratch.0);
    assert_eq!(last.as_ref(), Some(&crumb));
    let crash = payload::app_crash(&crashes::Crash { kind: "panic", location: None, last });
    assert_eq!(crash["name"].as_str(), Some("app_crash"));
    assert_eq!(crash["params"]["last_feature"].as_str(), Some("split-right"));
    assert_eq!(crash["params"]["last_category"].as_str(), Some("action"));
    assert_eq!(crash["params"]["last_panel"].as_str(), Some("palette"));
}

#[test]
fn a_breadcrumb_edited_to_hold_a_path_sends_no_path() {
    let scratch = Scratch::new("breadcrumb-path");
    std::fs::write(scratch.0.join(breadcrumb::FILE), "feature=C:\\Users\\x\\file.txt\ncategory=action\n").unwrap();
    assert_eq!(breadcrumb::read(&scratch.0), None);
}

/// TDD section 7, test 11, for the payload: a failed use is `errors: 1` on its `feature` row and one
/// `feature_error` of its kind. The process level half is `e5_telemetry_counts_a_failed_action` in
/// termoil-cli's E5 suite.
#[test]
fn a_failed_use_is_an_error_on_its_feature_and_a_feature_error() {
    let mut tally = BTreeMap::new();
    tally.insert((Category::Action, "search-next".to_string()), Count { uses: 1, errors: 1 });
    // A failure whose use went in an earlier request has no feature row of its own.
    tally.insert((Category::Action, "install-update".to_string()), Count { uses: 0, errors: 1 });
    let (rows, _) = payload::feature_rows(tally, 10);
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0]["params"]["uses"].as_u64(), rows[0]["params"]["errors"].as_u64()), (Some(1), Some(1)));
    let mut failures = BTreeMap::new();
    let kind = error_kind("search-next", &termoil_protocol::ActionError::Failed("no search is active".into()));
    failures.insert((Category::Action, "search-next".to_string(), kind), 1);
    let (errors, left) = payload::failure_rows(failures, 10);
    assert!(left.is_empty());
    assert_eq!(errors[0]["name"].as_str(), Some("feature_error"));
    assert_eq!(errors[0]["params"]["kind"].as_str(), Some("invalid_input"));
    assert_eq!(errors[0]["params"]["uses"].as_u64(), Some(1));
}

#[test]
fn error_kinds_come_from_the_error_and_the_action_never_the_message() {
    use termoil_protocol::ActionError;
    assert_eq!(error_kind("new-tab", &ActionError::BadArgs("x".into())), "invalid_input");
    assert_eq!(error_kind("focus-pane", &ActionError::NotFound("pane 9".into())), "invalid_input");
    assert_eq!(error_kind("wait-prompt", &ActionError::Timeout), "timeout");
    assert_eq!(error_kind("check-for-updates", &ActionError::Failed("x".into())), "network");
    assert_eq!(error_kind("new-tab", &failed()), "io");
    for kind in [error_kind("a", &ActionError::Timeout), error_kind("b", &failed())] {
        assert!(ERROR_KINDS.contains(&kind));
    }
}

#[test]
fn panels_outside_the_list_are_the_terminal() {
    assert_eq!(PANELS[0], "terminal");
    assert!(PANELS.contains(&"settings"));
}

/// TDD section 7, test 13 support: writes one real body for each event to the file named by
/// `TERMOIL_CONTRACT_BODIES`, one per line, for `tools/telemetry/validate-ga4.cjs` to post to GA4's
/// validation endpoint. Ignored in an ordinary run; the script runs it.
#[test]
#[ignore]
fn write_one_body_for_each_event() {
    let path = std::env::var("TERMOIL_CONTRACT_BODIES").expect("TERMOIL_CONTRACT_BODIES names the output file");
    let lines: String = every_event()
        .into_iter()
        .flat_map(|e| payload::bodies(&context(), vec![e], payload::now_micros()))
        .map(|b| format!("{b}\n"))
        .collect();
    std::fs::write(path, lines).unwrap();
}

// task-3270: the crash's kind and location, and native crashes.

/// Set in the child process of `a_panic_in_a_child_process_is_sent_with_its_location_and_breadcrumb`.
const CRASH_CHILD: &str = "TERMOIL_TEST_CRASH_CHILD";

/// The child half of the test below: does nothing unless [`CRASH_CHILD`] names a telemetry folder, and then
/// starts like Termoil does (lock, breadcrumb, panic hook) and panics.
#[test]
fn crash_child_process() {
    let Some(folder) = std::env::var_os(CRASH_CHILD).map(std::path::PathBuf::from) else { return };
    crashes::mark_running(&folder, std::process::id());
    breadcrumb::set_folder(folder.clone());
    breadcrumb::note("action", "split-right", "palette");
    crate::crash::install();
    panic!("the crash test's panic");
}

/// TDD section 7, test 10, end to end: a process that panics leaves a report, its location and its
/// breadcrumb, and the next start sends `app_crash` with `kind` `panic`, `last_feature` and `crash_location`.
#[test]
fn a_panic_in_a_child_process_is_sent_with_its_location_and_breadcrumb() {
    let scratch = Scratch::new("child-panic");
    let folder = scratch.0.join("telemetry");
    let crashes_dir = scratch.0.join("crashes");
    assert!(!crashed_since_last_start(&crashes_dir, &folder), "nothing before the child runs");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "telemetry::tests::crash_child_process", "--test-threads", "1", "--nocapture"])
        .env(CRASH_CHILD, &folder)
        .env("TERMOIL_DATA_DIR", &scratch.0)
        .output()
        .unwrap();
    assert!(!status.status.success(), "the child panicked");
    // The next start.
    let panicked = crashed_since_last_start(&crashes_dir, &folder);
    assert!(panicked, "the child wrote a crash report");
    let crash = crashes::previous_crash(panicked, &folder, std::process::id(), |_| false).expect("a crash");
    let event = payload::app_crash(&crash);
    assert_eq!(event["params"]["kind"].as_str(), Some("panic"));
    assert_eq!(event["params"]["last_feature"].as_str(), Some("split-right"));
    let location = event["params"]["crash_location"].as_str().unwrap_or_default();
    assert!(location.starts_with("crates/termoil-app/src/telemetry/tests.rs:"), "{location}");
    assert!(!folder.join(crashes::LOCATION_FILE).exists(), "the location is sent once");
    assert!(crashes::previous_crash(false, &folder, std::process::id(), |_| false).is_none(), "and only once");
}

#[test]
fn a_lock_left_by_a_process_that_has_gone_is_a_native_crash() {
    let scratch = Scratch::new("native");
    let folder = &scratch.0;
    std::fs::write(folder.join("running-4294967294.lock"), "").unwrap();
    std::fs::write(folder.join("running-77.lock"), "").unwrap();
    let crash = crashes::previous_crash(false, folder, 1, |pid| pid == 77).expect("a native crash");
    assert_eq!(crash.kind, "native");
    assert_eq!(crash.location, None);
    assert!(!folder.join("running-4294967294.lock").exists(), "the gone process's lock is removed");
    assert!(folder.join("running-77.lock").exists(), "a running process's lock stays");
    assert!(crashes::previous_crash(false, folder, 1, |pid| pid == 77).is_none(), "counted once");
    assert_eq!(payload::app_crash(&crash)["params"]["kind"].as_str(), Some("native"));
}

#[test]
fn a_clean_exit_leaves_no_lock() {
    let scratch = Scratch::new("clean-exit");
    crashes::mark_running(&scratch.0, 4294967293);
    assert!(scratch.0.join("running-4294967293.lock").exists());
    crashes::clean_exit();
    assert!(!scratch.0.join("running-4294967293.lock").exists());
    assert!(crashes::previous_crash(false, &scratch.0, 1, |_| false).is_none());
}

#[test]
fn a_crash_location_never_holds_a_folder_on_the_machine() {
    assert_eq!(crashes::location_name("crates/termoil-render/src/gpu.rs", 575), "crates/termoil-render/src/gpu.rs:575");
    let registry =
        "/Users/someone/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/wgpu-30.0.2/src/backend/wgpu_core.rs";
    assert_eq!(crashes::location_name(registry, 694), "wgpu-30.0.2/src/backend/wgpu_core.rs:694");
    let windows = "C:\\Users\\someone\\.cargo\\registry\\src\\index.crates.io-x\\vello_gpu-0.0.4\\src\\lib.rs";
    assert_eq!(crashes::location_name(windows, 9), "vello_gpu-0.0.4/src/lib.rs:9");
    assert_eq!(crashes::location_name("/rustc/abc123/library/core/src/option.rs", 2), "library/core/src/option.rs:2");
    assert_eq!(crashes::location_name("/home/someone/private/thing.rs", 3), "thing.rs:3");
    assert_eq!(crashes::location_name("/home/some one/odd name.rs", 3), "other");
    assert!(crashes::location_name(&format!("crates/{}.rs", "a".repeat(300)), 12345).len() <= 100);
}

#[test]
fn a_location_file_edited_to_hold_a_message_sends_nothing() {
    let scratch = Scratch::new("location-edit");
    std::fs::write(scratch.0.join(crashes::LOCATION_FILE), "called unwrap on C:\\secret").unwrap();
    assert_eq!(crashes::take_location(&scratch.0), None);
}

/// task-3270: the key that opens the palette is noted before the palette opens, so the panel is written
/// again when it changes.
#[test]
fn moving_to_another_panel_updates_the_breadcrumb() {
    let scratch = Scratch::new("panel");
    breadcrumb::set_folder(scratch.0.clone());
    breadcrumb::note("action", "command-palette", "terminal");
    breadcrumb::note_panel("palette");
    let crumb = breadcrumb::read(&scratch.0).expect("a breadcrumb");
    assert_eq!((crumb.feature.as_str(), crumb.panel.as_str()), ("command-palette", "palette"));
}
