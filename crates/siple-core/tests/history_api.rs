//! Call history end to end: two peer-mode accounts in one app call each other over loopback and
//! the history is read back through the control API (`history.*`).
#![cfg(unix)]

mod common;

use std::time::Duration;

use common::{Rig, client, establish, free_udp_port, rig, seq, start_app};
use serde_json::{Value, json};
use siple_core::control::client::{ClientError, ControlClient};

/// Waits for `n` `history.added` events after `since`; returns their `data` (the entries).
async fn wait_added(c: &mut ControlClient, since: u64, n: usize) -> Vec<Value> {
    let mut got: Vec<Value> = Vec::new();
    let mut at = since;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while got.len() < n {
        assert!(
            std::time::Instant::now() < deadline,
            "only {} of {n} history.added events: {got:?}",
            got.len()
        );
        let r = c
            .call(
                "events.poll",
                json!({"since": at, "kinds":["history.added"], "timeout_ms": 2000}),
            )
            .await
            .unwrap();
        for e in r["events"].as_array().unwrap() {
            assert_eq!(e["kind"], "history.added");
            got.push(e.clone());
        }
        at = r["next_seq"].as_u64().unwrap();
    }
    got.into_iter().map(|e| e["data"].clone()).collect()
}

fn entry_of<'a>(entries: &'a [Value], account: &str) -> &'a Value {
    entries
        .iter()
        .find(|e| e["account"] == account)
        .unwrap_or_else(|| panic!("no entry for {account} in {entries:?}"))
}

/// alice dials bob; returns `(alice call, bob call)` once bob rings.
async fn dial_and_ring(r: &mut Rig) -> (String, String) {
    let b_seq = seq(&mut r.b).await;
    let d =
        r.a.call(
            "call.dial",
            json!({"account":"alice","target":r.bob_uri,"source":"silence","sink":"null"}),
        )
        .await
        .unwrap();
    let ringing =
        r.b.call(
            "call.wait_for",
            json!({"account":"bob","state":"ringing","since":b_seq,"timeout_ms":30_000}),
        )
        .await
        .unwrap();
    (
        d["call_id"].as_str().unwrap().to_string(),
        ringing["call"]["id"].as_str().unwrap().to_string(),
    )
}

async fn list(c: &mut ControlClient, params: Value) -> Value {
    c.call("history.list", params).await.unwrap()
}

fn is_invalid_params(e: &ClientError) -> bool {
    matches!(e, ClientError::Api(a) if a.to_string().contains("invalid_params"))
}

#[tokio::test(flavor = "multi_thread")]
async fn busy_and_declined() {
    let mut r = rig("").await;
    let s = seq(&mut r.a).await;
    let (a_call, b_call) = dial_and_ring(&mut r).await;
    r.b.call("call.reject", json!({"call_id": b_call, "code": 486}))
        .await
        .unwrap();
    let added = wait_added(&mut r.a, s, 2).await;
    let alice = entry_of(&added, "alice");
    assert_eq!(alice["direction"], "outbound");
    assert_eq!(alice["outcome"], "busy");
    assert_eq!(alice["target"], r.bob_uri.as_str());
    assert_eq!(alice["end"]["code"], 486);
    let bob = entry_of(&added, "bob");
    assert_eq!(bob["direction"], "inbound");
    assert_eq!(bob["outcome"], "declined");
    assert!(bob["remote_uri"].as_str().unwrap().contains("alice"));
    // The events carry the call id of the finished call.
    let ev =
        r.a.call(
            "events.poll",
            json!({"since": s, "kinds":["history.added"], "account":"alice", "timeout_ms": 2000}),
        )
        .await
        .unwrap();
    assert_eq!(ev["events"][0]["call_id"], a_call.as_str());
    // Declined is not a missed call.
    assert_eq!(list(&mut r.a, json!({"limit":0})).await["unseen_missed"], 0);
    r.app.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn answered_call_is_recorded_on_both_sides() {
    let mut r = rig("").await;
    let s = seq(&mut r.a).await;
    let (a_call, _b_call) = establish(&mut r).await;
    r.a.call("call.hangup", json!({"call_id": a_call}))
        .await
        .unwrap();
    let added = wait_added(&mut r.a, s, 2).await;
    for who in ["alice", "bob"] {
        let e = entry_of(&added, who);
        assert_eq!(e["outcome"], "answered", "{who}");
        assert!(e["talk_secs"].as_i64().unwrap() >= 0);
        assert!(e["answered_at"].is_string());
        assert!(e["callback"].is_string(), "{who}: {e}");
        assert!(e["sip_call_id"].is_string());
        assert_eq!(e["refused"], Value::Null);
    }
    // history.added carries exactly the list shape.
    let l = list(&mut r.a, json!({})).await;
    assert_eq!(l["total"], 2);
    for e in &added {
        assert!(l["entries"].as_array().unwrap().contains(e), "{e}");
    }
    r.app.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_and_missed_drive_the_badge() {
    let mut r = rig("").await;
    let s = seq(&mut r.a).await;
    let (a_call, _b_call) = dial_and_ring(&mut r).await;
    r.a.call("call.hangup", json!({"call_id": a_call}))
        .await
        .unwrap();
    let added = wait_added(&mut r.a, s, 2).await;
    assert_eq!(entry_of(&added, "alice")["outcome"], "cancelled");
    assert_eq!(entry_of(&added, "bob")["outcome"], "missed");
    let l = list(&mut r.a, json!({"outcome":["missed","refused"]})).await;
    assert_eq!(l["total"], 1);
    assert_eq!(l["unseen_missed"], 1);
    assert_eq!(l["seen_through"], 0);
    let seen_seq = seq(&mut r.a).await;
    let m = r.a.call("history.mark_seen", json!({})).await.unwrap();
    assert_eq!(m["unseen_missed"], 0);
    let id = entry_of(&added, "bob")["id"].as_u64().unwrap();
    assert_eq!(m["seen_through"], id);
    let ev =
        r.a.call(
            "events.poll",
            json!({"since": seen_seq, "kinds":["history.seen"], "timeout_ms": 2000}),
        )
        .await
        .unwrap();
    assert_eq!(ev["events"][0]["data"]["unseen_missed"], 0);
    assert_eq!(list(&mut r.a, json!({"limit":0})).await["unseen_missed"], 0);
    r.app.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dnd_is_recorded_as_refused() {
    let mut r = rig("").await;
    r.b.call("account.set_dnd", json!({"account":"bob","enabled":true}))
        .await
        .unwrap();
    let s = seq(&mut r.a).await;
    r.a.call(
        "call.dial",
        json!({"account":"alice","target":r.bob_uri,"source":"silence","sink":"null"}),
    )
    .await
    .unwrap();
    let added = wait_added(&mut r.a, s, 2).await;
    let bob = entry_of(&added, "bob");
    assert_eq!(bob["outcome"], "refused");
    assert_eq!(bob["refused"], "dnd");
    assert_eq!(bob["direction"], "inbound");
    assert_eq!(bob["end"]["reason"], "dnd");
    assert_eq!(bob["end"]["code"], 486);
    assert_eq!(bob["sip_call_id"], Value::Null);
    assert_eq!(entry_of(&added, "alice")["outcome"], "busy");
    assert_eq!(list(&mut r.a, json!({"limit":0})).await["unseen_missed"], 1);
    r.app.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn filters_paging_delete_and_clear() {
    let mut r = rig("").await;
    // Three calls: answered, cancelled, busy.
    let s = seq(&mut r.a).await;
    let (a1, _) = establish(&mut r).await;
    r.a.call("call.hangup", json!({"call_id": a1}))
        .await
        .unwrap();
    wait_added(&mut r.a, s, 2).await;
    let s = seq(&mut r.a).await;
    let (a2, _) = dial_and_ring(&mut r).await;
    r.a.call("call.hangup", json!({"call_id": a2}))
        .await
        .unwrap();
    wait_added(&mut r.a, s, 2).await;
    let s = seq(&mut r.a).await;
    let (_, b3) = dial_and_ring(&mut r).await;
    r.b.call("call.reject", json!({"call_id": b3, "code": 486}))
        .await
        .unwrap();
    wait_added(&mut r.a, s, 2).await;

    let all = list(&mut r.a, json!({})).await;
    assert_eq!(all["total"], 6);
    assert_eq!(all["next_cursor"], Value::Null);
    assert_eq!(all["enabled"], true);
    assert!(all["rev"].as_u64().unwrap() > 0);
    assert!(all["event_seq"].as_u64().is_some());
    // Newest first (by millisecond; ties go by id).
    let times: Vec<&str> = all["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["started_at"].as_str().unwrap()[..23])
        .collect();
    assert!(times.windows(2).all(|w| w[0] >= w[1]), "{times:?}");

    assert_eq!(
        list(&mut r.a, json!({"direction":"inbound"})).await["total"],
        3
    );
    assert_eq!(
        list(&mut r.a, json!({"outcome":"answered"})).await["total"],
        2
    );
    assert_eq!(
        list(&mut r.a, json!({"outcome":["busy","cancelled"]})).await["total"],
        2
    );
    assert_eq!(list(&mut r.a, json!({"account":"bob"})).await["total"], 3);
    assert_eq!(list(&mut r.a, json!({"query":"ALICE"})).await["total"], 3);
    assert_eq!(list(&mut r.a, json!({"query":"nobody"})).await["total"], 0);
    assert_eq!(
        list(&mut r.a, json!({"since":"2000-01-01T00:00:00Z"})).await["total"],
        6
    );
    assert_eq!(
        list(&mut r.a, json!({"until":"2000-01-01T00:00:00Z"})).await["total"],
        0
    );
    let counts = list(&mut r.a, json!({"limit":0})).await;
    assert_eq!(counts["entries"], json!([]));
    assert_eq!(counts["total"], 6);

    // Paging by cursor visits every entry once.
    let mut ids = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let mut p = json!({"limit": 4});
        if !cursor.is_null() {
            p["cursor"] = cursor.clone();
        }
        let page = list(&mut r.a, p).await;
        ids.extend(
            page["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["id"].as_u64().unwrap()),
        );
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    let expect: Vec<u64> = all["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_u64().unwrap())
        .collect();
    assert_eq!(ids, expect);

    // Bad params.
    for bad in [
        json!({"direction":"sideways"}),
        json!({"outcome":"vanished"}),
        json!({"outcome":[]}),
        json!({"since":"yesterday"}),
        json!({"limit":501}),
        json!({"cursor":"nope"}),
        json!({"bogus":1}),
    ] {
        let e = r.a.call("history.list", bad.clone()).await.unwrap_err();
        assert!(is_invalid_params(&e), "{bad}: {e}");
    }

    // delete
    let victim = expect[0];
    let del =
        r.a.call("history.delete", json!({"ids":[victim, 1]}))
            .await
            .unwrap();
    assert_eq!(del["deleted"], 1);
    assert_eq!(del["missing"], json!([1]));
    assert_eq!(del["persisted"], true);
    assert_eq!(list(&mut r.a, json!({})).await["total"], 5);
    let text = std::fs::read_to_string(r.dir.path().join("history.jsonl")).unwrap();
    assert_eq!(text.lines().count(), 5);
    for bad in [json!({}), json!({"ids":[]}), json!({"ids":[0]})] {
        let e = r.a.call("history.delete", bad.clone()).await.unwrap_err();
        assert!(is_invalid_params(&e), "{bad}: {e}");
    }

    // clear
    for bad in [
        json!({}),
        json!({"all":true,"account":"bob"}),
        json!({"all":false}),
    ] {
        let e = r.a.call("history.clear", bad.clone()).await.unwrap_err();
        assert!(is_invalid_params(&e), "{bad}: {e}");
    }
    let c =
        r.a.call("history.clear", json!({"account":"bob"}))
            .await
            .unwrap();
    assert_eq!(c["persisted"], true);
    assert!(c["deleted"].as_u64().unwrap() >= 2);
    assert_eq!(list(&mut r.a, json!({"account":"bob"})).await["total"], 0);
    let c =
        r.a.call("history.clear", json!({"all":true}))
            .await
            .unwrap();
    assert_eq!(list(&mut r.a, json!({})).await["total"], 0);
    assert!(c["deleted"].as_u64().unwrap() > 0);
    assert!(!r.dir.path().join("history.jsonl").exists());
    r.app.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn entry_is_listed_before_the_call_state_ended_event_is_logged() {
    let mut r = rig("").await;
    let mut expected = 0;
    for _ in 0..3 {
        let s = seq(&mut r.a).await;
        let (a_call, _) = dial_and_ring(&mut r).await;
        r.a.call("call.hangup", json!({"call_id": a_call}))
            .await
            .unwrap();
        // Poll the event log for the ended state, then list at once.
        let mut at = s;
        'wait: loop {
            let p = r
                .a
                .call(
                    "events.poll",
                    json!({"since": at, "kinds":["call.state"], "call_id": a_call, "timeout_ms": 2000}),
                )
                .await
                .unwrap();
            for e in p["events"].as_array().unwrap() {
                if e["data"]["state"] == "ended" {
                    break 'wait;
                }
            }
            at = p["next_seq"].as_u64().unwrap();
        }
        // The entry of *this* call is already listed: one more than the rounds before.
        expected += 1;
        let l = list(&mut r.a, json!({"account":"alice"})).await;
        assert_eq!(l["total"], expected);
        wait_added(&mut r.a, s, 2).await;
    }
    let n = list(&mut r.a, json!({"account":"alice"})).await["total"].clone();
    assert_eq!(n, 3);
    r.app.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn config_edit_toggles_recording_and_applies_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let (pa, pb) = (free_udp_port(), free_udp_port());
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        format!(
            "{}{}",
            common::acct("alice", pa, ""),
            common::acct("bob", pb, "")
        ),
    )
    .unwrap();
    // 20 stored calls from "a previous run".
    let base = chrono::Utc::now() - chrono::Duration::hours(1);
    let mut lines = String::new();
    for i in 0..20u64 {
        let t = base + chrono::Duration::minutes(i as i64);
        lines.push_str(
            &json!({
                "v": 1, "id": 1_000 + i, "direction": "inbound", "outcome": "answered",
                "account": "alice", "local_uri": "sip:alice@pbx.example.test",
                "remote_uri": format!("sip:10{i:02}@pbx.example.test"),
                "started_at": t, "answered_at": t, "ended_at": t,
                "end": {"code": 200, "reason": "OK", "by": "remote", "cause": "remote_hangup"},
            })
            .to_string(),
        );
        lines.push('\n');
    }
    std::fs::write(dir.path().join("history.jsonl"), lines).unwrap();
    let app = start_app(&path).await;
    let mut a = client(&app, "a").await;
    let mut b = client(&app, "b").await;
    assert_eq!(list(&mut a, json!({"limit":0})).await["total"], 20);

    // Recording off: a finished call adds nothing.
    a.call(
        "config.edit",
        json!({"edits":[{"op":"set_section","section":"history","key":"enabled","value":false}]}),
    )
    .await
    .unwrap();
    assert_eq!(list(&mut a, json!({"limit":0})).await["enabled"], false);
    let s = seq(&mut a).await;
    let d = a
        .call(
            "call.dial",
            json!({"account":"alice","target":format!("sip:bob@127.0.0.1:{pb}"),
                   "source":"silence","sink":"null"}),
        )
        .await
        .unwrap();
    let call = d["call_id"].as_str().unwrap().to_string();
    b.call(
        "call.wait_for",
        json!({"account":"bob","state":"ringing","since":s,"timeout_ms":30_000}),
    )
    .await
    .unwrap();
    a.call("call.hangup", json!({"call_id": call}))
        .await
        .unwrap();
    a.call(
        "call.wait_for",
        json!({"call_id": call, "state":"ended","timeout_ms":30_000}),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(list(&mut a, json!({"limit":0})).await["total"], 20);

    // Lowering the cap deletes at once, in memory and in the file.
    let s = seq(&mut a).await;
    a.call(
        "config.edit",
        json!({"edits":[{"op":"set_section","section":"history","key":"max_entries","value":10}]}),
    )
    .await
    .unwrap();
    let l = list(&mut a, json!({"limit":100})).await;
    assert_eq!(l["total"], 10);
    assert_eq!(l["entries"][9]["id"], 1_010, "the oldest were dropped");
    let ev = a
        .call(
            "events.poll",
            json!({"since": s, "kinds":["history.removed"], "timeout_ms": 2000}),
        )
        .await
        .unwrap();
    assert_eq!(ev["events"][0]["data"]["reason"], "retention");
    assert_eq!(ev["events"][0]["data"]["count"], 10);
    let file = dir.path().join("history.jsonl");
    let mut lines = 0;
    for _ in 0..50 {
        lines = std::fs::read_to_string(&file).unwrap().lines().count();
        if lines == 10 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(lines, 10);
    app.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn quitting_while_ringing_is_recorded_and_survives_a_restart() {
    let mut r = rig("").await;
    let (_a_call, _b_call) = dial_and_ring(&mut r).await;
    let path = r.path();
    let dir = r.dir.path().to_path_buf();
    let Rig { app, a, b, .. } = r;
    drop((a, b));
    app.shutdown().await;

    let text = std::fs::read_to_string(dir.join("history.jsonl")).unwrap();
    assert_eq!(text.lines().count(), 2, "{text}");
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("history.jsonl"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let app = start_app(&path).await;
    let mut c = client(&app, "c").await;
    let l = list(&mut c, json!({})).await;
    assert_eq!(l["total"], 2);
    let entries = l["entries"].as_array().unwrap();
    assert_eq!(entry_of(entries, "bob")["outcome"], "missed");
    assert_eq!(entry_of(entries, "bob")["direction"], "inbound");
    assert_eq!(entry_of(entries, "alice")["outcome"], "cancelled");
    assert_eq!(l["unseen_missed"], 1);
    app.shutdown().await;
}
