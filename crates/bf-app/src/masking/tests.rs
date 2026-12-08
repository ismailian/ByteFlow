use super::*;

fn l(remote: &str, real: &str, modified: i64) -> Listed {
    Listed { remote: remote.into(), real: real.into(), modified: Some(modified) }
}

#[test]
fn plan_moves_only_what_differs() {
    let steps = plan(vec![l("a.txt", "a.txt", 1), l("mmm", "b.txt", 1)], |r| if r == "a.txt" { "xxx".into() } else { "mmm".into() });
    assert_eq!(steps, vec![Step::Move { from: "a.txt".into(), to: "xxx".into(), real: "a.txt".into() }]);
}

#[test]
fn plan_keeps_the_newest_duplicate() {
    // An old plain copy and a newer masked one of the same file.
    let steps = plan(vec![l("a.txt", "a.txt", 1), l("mmm", "a.txt", 5)], |_| "mmm".into());
    assert_eq!(steps, vec![Step::Drop { remote: "a.txt".into() }]);
    // The newest is in the wrong place: it moves over the stale one there.
    let steps = plan(vec![l("a.txt", "a.txt", 9), l("mmm", "a.txt", 5)], |_| "mmm".into());
    assert_eq!(steps, vec![Step::Move { from: "a.txt".into(), to: "mmm".into(), real: "a.txt".into() }]);
}

#[test]
fn map_survives_reload_and_falls_back_to_identity() {
    let d = tempfile::tempdir().unwrap();
    let m = NameMasker::load(d.path().join(MASK_STATE_FILE));
    assert!(!m.in_use());
    let masked = "abcdefghijklmnopqrstuvwxyz";
    m.record(masked, "Taxes/a.pdf");
    assert_eq!(m.remote("Taxes/a.pdf"), masked);
    assert_eq!(m.real(masked).as_deref(), Some("Taxes/a.pdf"));
    assert_eq!(m.remote("plain.txt"), "plain.txt");
    assert_eq!(m.real("plain.txt").as_deref(), Some("plain.txt"));
    assert_eq!(m.real("zzzzzzzzzzzzzzzzzzzzzzzzzz"), None, "unknown masked key needs a restore");
    // Flags off and no key: writes stay plain.
    assert_eq!(m.for_write("new.txt").unwrap(), WriteTarget { remote: "new.txt".into(), attr: None });

    std::fs::write(d.path().join(MASK_STATE_FILE), serde_json::to_vec(&m.inner.read().state).unwrap()).unwrap();
    let again = NameMasker::load(d.path().join(MASK_STATE_FILE));
    assert_eq!(again.remote("Taxes/a.pdf"), masked);

    again.forget("Taxes/a.pdf");
    assert_eq!(again.remote("Taxes/a.pdf"), "Taxes/a.pdf");
    assert!(!again.in_use());
}

#[test]
fn masking_without_a_key_refuses_to_write_plain() {
    let d = tempfile::tempdir().unwrap();
    let m = NameMasker::load(d.path().join(MASK_STATE_FILE));
    m.write(|i| i.state.files = true);
    assert!(m.for_write("secret.pdf").is_err(), "never silently uploads a clear name");
}

#[test]
fn restore_infers_toggles_until_set_here() {
    let d = tempfile::tempdir().unwrap();
    let m = NameMasker::load(d.path().join(MASK_STATE_FILE));
    let k = b"0123456789abcdef0123456789abcdef";
    m.infer_flags(&masked_key("Taxes/a.pdf", false, true, k), "Taxes/a.pdf");
    assert_eq!(m.flags(), (false, true));
    m.infer_flags(&masked_key("Taxes/", true, false, k), "Taxes/");
    assert_eq!(m.flags(), (true, true));
    // Once set on this computer, the bucket no longer overrides it.
    let m2 = NameMasker::load(d.path().join("other.json"));
    m2.write(|i| i.state.configured = true);
    m2.infer_flags(&masked_key("Taxes/a.pdf", true, true, k), "Taxes/a.pdf");
    assert_eq!(m2.flags(), (false, false));
}
