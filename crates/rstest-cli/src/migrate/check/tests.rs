use super::*;

#[test]
fn accumulate_unstable_groups_by_site_and_counts_will_bail() {
    // Two ids on one site (an address => will-bail, and a plain label), plus
    // a uuid id on a second site. will_bail_total counts address + uuid.
    let ids = [
        "a.py::t[<obj at 0x10ae4e660>]",
        "a.py::t[plain-label]",
        "b.py::u[efc8cccd-21d0-45ee-a84e-5b9e5f2ce0fd]",
    ];
    let (by_site, will_bail) = accumulate_unstable(&ids);
    assert_eq!(will_bail, 2, "address + uuid are per-process unstable");
    assert_eq!(by_site.len(), 2, "grouped into two sites");
    let a = &by_site["a.py::t"];
    assert!(a.will_bail(), "the address id makes the site will-bail");
    assert_eq!(a.counts["address"], 1);
    assert_eq!(a.counts["other"], 1);
    // worst tracks the will-bail kind and keeps ITS sample (the address).
    assert!(a.sample.contains("0x10ae4e660"));
    let b = &by_site["b.py::u"];
    assert!(b.will_bail());
    assert_eq!(b.counts["uuid"], 1);
}

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn order_unstable_flags_site_with_same_ids_in_another_order() {
    let r1 = ids(&["a.py::t[x]", "a.py::t[y]", "a.py::u", "b.py::v[1]"]);
    let r2 = ids(&["a.py::t[y]", "a.py::t[x]", "a.py::u", "b.py::v[1]"]);
    let got = order_unstable(&r1, &r2);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].site, "a.py::t");
    assert_eq!(got[0].ids, 2);
    assert_eq!(got[0].sample, "x");
    let doc = serde_json::to_value(order_json(&got, |_| false)).unwrap();
    assert_eq!(doc[0]["kinds"]["order"], 2);
    assert_eq!(doc[0]["will_bail"], true);
    assert!(doc[0]["fix"].as_str().unwrap().contains("PYTHONHASHSEED"));
}

#[test]
fn order_unstable_ignores_identical_order_and_set_only_differences() {
    let r1 = ids(&["a.py::t[x]", "a.py::t[y]"]);
    assert!(order_unstable(&r1, &r1).is_empty());
    // An id present in only one run is the id check's job, not order's.
    let r2 = ids(&["a.py::t[x]", "a.py::t[z]", "a.py::t[y]"]);
    assert!(order_unstable(&r1, &r2).is_empty());
}

#[test]
fn order_unstable_cross_site_reorder_names_first_divergence() {
    let r1 = ids(&["a.py::t", "b.py::u"]);
    let r2 = ids(&["b.py::u", "a.py::t"]);
    let got = order_unstable(&r1, &r2);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].site, "a.py::t");
}

#[test]
fn accumulate_unstable_may_bail_site_is_not_will_bail() {
    let ids = ["a.py::t[2026-09-08]"]; // time -> may bail, not will
    let (by_site, will_bail) = accumulate_unstable(&ids);
    assert_eq!(will_bail, 0);
    assert!(!by_site["a.py::t"].will_bail());
    assert_eq!(by_site["a.py::t"].counts["time"], 1);
}

#[test]
fn unstable_json_carries_site_kinds_and_allow_flag() {
    let ids = ["a.py::t[<obj at 0x10ae4e660>]", "b.py::u[plain]"];
    let (by_site, _) = accumulate_unstable(&ids);
    let docs = serde_json::to_value(unstable_json(&by_site, |s| s == "b.py::u")).unwrap();
    let docs = docs.as_array().unwrap();
    assert_eq!(docs.len(), 2);
    let a = docs.iter().find(|d| d["site"] == "a.py::t").unwrap();
    assert_eq!(a["will_bail"], true);
    assert_eq!(a["allowed"], false);
    assert_eq!(a["kinds"]["address"], 1);
    assert!(a["fix"].as_str().unwrap().contains("repr"));
    let b = docs.iter().find(|d| d["site"] == "b.py::u").unwrap();
    assert_eq!(b["will_bail"], false);
    assert_eq!(b["allowed"], true, "the allow predicate marks this site");
}

#[test]
fn check_doc_has_versioned_envelope() {
    let (by_site, _) = accumulate_unstable(&["a.py::t[<obj at 0x1>]"]);
    let unstable = unstable_json(&by_site, |_| false);
    let doc = serde_json::to_value(check_doc(false, 12, 3, &unstable, None)).unwrap();
    assert_eq!(doc["meta"]["schema"], 1);
    assert_eq!(doc["meta"]["runner"], "rstest");
    assert_eq!(doc["meta"]["kind"], "migrate-check");
    assert_eq!(doc["ready"], false);
    assert_eq!(doc["tests_collected"], 12);
    assert_eq!(doc["will_bail_count"], 3);
    assert_eq!(doc["unstable_ids"][0]["site"], "a.py::t");
    assert!(doc["parallel"].is_null());
}

#[test]
fn parallel_report_shapes_per_outcome() {
    // Not run: only `ran` is emitted; the rest are skipped, not null.
    assert_eq!(
        serde_json::to_value(ParallelReport::not_run()).unwrap(),
        serde_json::json!({ "ran": false })
    );
    assert_eq!(
        serde_json::to_value(ParallelReport::ready(2)).unwrap(),
        serde_json::json!({ "ran": true, "ready": true, "findings": [], "preexisting": 2 })
    );
    let finding = Finding {
        allowed: false,
        fix: "f".into(),
        nodeid: "a.py::t".into(),
        polluter: None,
        verdict: "v".into(),
        why: "w".into(),
    };
    let blocked = serde_json::to_value(ParallelReport::blocked(vec![finding], 1)).unwrap();
    assert_eq!(blocked["ran"], true);
    assert_eq!(blocked["ready"], false);
    assert_eq!(blocked["preexisting"], 1);
    assert_eq!(blocked["findings"][0]["nodeid"], "a.py::t");
    assert!(blocked["findings"][0]["polluter"].is_null());
}

#[test]
fn polluter_json_maps_each_variant() {
    fn to_value(p: Option<&Polluter>) -> serde_json::Value {
        serde_json::to_value(polluter_json(p)).unwrap()
    }
    assert_eq!(
        to_value(Some(&Polluter::OtherFile("x.py".into()))),
        serde_json::json!({ "kind": "other_file", "file": "x.py" })
    );
    assert_eq!(
        to_value(Some(&Polluter::SameFile("y.py".into()))),
        serde_json::json!({ "kind": "same_file", "file": "y.py" })
    );
    assert_eq!(
        to_value(Some(&Polluter::NotReproducible)),
        serde_json::json!({ "kind": "not_reproducible" })
    );
    assert!(to_value(None).is_null());
}

#[test]
fn findings_json_joins_verdict_advice_and_polluter() {
    let migration_owned = [
        ("a.py::victim".to_string(), Verdict::Isolation),
        ("b.py::order".to_string(), Verdict::OrderDependency),
    ];
    let migration: Vec<&(String, Verdict)> = migration_owned.iter().collect();
    let mut polluter: BTreeMap<&str, Polluter> = BTreeMap::new();
    polluter.insert("a.py::victim", Polluter::OtherFile("c.py".into()));
    let docs = serde_json::to_value(findings_json(
        &migration,
        &polluter,
        &BTreeMap::new(),
        |n| n == "b.py::order",
    ))
    .unwrap();
    let docs = docs.as_array().unwrap();

    let v = &docs[0];
    assert_eq!(v["nodeid"], "a.py::victim");
    assert_eq!(v["verdict"], Verdict::Isolation.title());
    assert_eq!(v["allowed"], false);
    assert_eq!(v["polluter"]["kind"], "other_file");
    assert_eq!(v["polluter"]["file"], "c.py");
    let (why, fix) = Verdict::Isolation.advice();
    assert_eq!(v["why"], why);
    assert_eq!(v["fix"], fix);

    let o = &docs[1];
    assert_eq!(o["allowed"], true, "the allow predicate marks this finding");
    assert!(o["polluter"].is_null(), "no bisect entry -> null polluter");
}
