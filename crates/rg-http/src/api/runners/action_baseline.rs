// Run on the same saved rows as the expansion test. Only dispatchable
// rows have a protocol. A deferred matrix is still a placeholder.
#[test]
fn action_baseline_protocols_match_6626b808c() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../rg-ci/src");
    let cases: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dir.join("actions_baseline_6626b808c.json")).unwrap(),
    )
    .unwrap();
    let mut actual = std::collections::BTreeMap::new();
    for (case, data) in cases.as_object().unwrap() {
        for (name, row) in data["rows"].as_object().unwrap() {
            if !row["deferred_matrix"].is_null() || !row["deferred_condition"].is_null() {
                continue;
            }
            let mut row = row.clone();
            for key in ["id", "stage_id"] {
                row[key] = 1.into();
            }
            for field in [
                "steps",
                "job_context",
                "artifacts",
                "cache_paths",
                "variables",
                "tags",
            ] {
                if !row[field].is_null() {
                    row[field] = row[field].to_string().into();
                }
            }
            let job = serde_json::from_value(row).unwrap();
            let minimum = (0..=255)
                .find(|protocol| super::lacking(&job, *protocol, &Default::default()).is_none())
                .unwrap();
            actual.insert(format!("{case}/{name}"), minimum);
        }
    }
    assert!(!actual.is_empty());
    let path = dir.join("actions_protocols_6626b808c.json");
    if std::env::var_os("WRITE_ACTION_BASELINE").is_some() {
        std::fs::write(path, serde_json::to_string_pretty(&actual).unwrap() + "\n").unwrap();
        return;
    }
    let expected: std::collections::BTreeMap<String, u32> =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(actual, expected);
}
