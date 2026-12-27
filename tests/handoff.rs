mod common;
use common::*;

#[test]
fn handoff_goes_back_and_forth() {
    let (a, b) = two();
    std::fs::create_dir_all(a.at("app")).unwrap();
    a.git("app", &["init", "-q", "-b", "main"]);
    a.commit("app", "a.txt", "1");
    a.write("app/HANDOFF.md", "# Shop\n\nKeep this line.\n");
    a.write("app/a.txt", "half done");
    let dry = a.run_in(&a.at("app"), &["handoff", "laptop", "--note", "Fix login", "--dry-run"]).ok();
    assert!(dry["handoff"]["content"].as_str().unwrap().contains("Fix login"));
    assert_eq!(a.read("app/HANDOFF.md"), "# Shop\n\nKeep this line.\n");
    assert!(!b.has("app"));

    a.run_in(&a.at("app"), &["handoff", "laptop", "--note", "Fix login"]).ok();
    let text = b.read("app/HANDOFF.md");
    for part in ["# Shop", "Keep this line.", "From: desktop", "Branch: main", "change a.txt", "a.txt (changed)", "Fix login"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("HANDOFF.md ("), "{text}");
    assert_eq!(b.read("app/a.txt"), "half done");
    // Running it again changes nothing.
    let v = a.run_in(&a.at("app"), &["handoff", "laptop", "--note", "Fix login"]).ok();
    assert_eq!((&v["handoff"]["changed"], &v["counts"]["changed"]), (&false.into(), &0.into()), "{v}");

    b.write("app/a.txt", "done");
    std::fs::write(b.at("note.txt"), "Now test it").unwrap();
    let note = b.at("note.txt");
    b.run_in(&b.at("app"), &["handoff", "desktop", "--note-file", note.to_str().unwrap()]).ok();
    let text = a.read("app/HANDOFF.md");
    assert!(text.contains("From: laptop") && text.contains("Now test it") && !text.contains("Fix login"), "{text}");
    assert!(text.contains("Keep this line."));
    assert_eq!(a.read("app/a.txt"), "done");
}

#[test]
fn failed_handoff_changes_nothing() {
    let (a, mut b) = two();
    a.write("app/a.txt", "1");
    b.kill_receiver();
    a.run_in(&a.at("app"), &["handoff", "laptop"]).code(3);
    assert!(!a.has("app/HANDOFF.md"));
    a.write("app/HANDOFF.md", "mine");
    a.run_in(&a.at("app"), &["handoff", "laptop"]).code(3);
    assert_eq!(a.read("app/HANDOFF.md"), "mine");
    a.write("app/.gitignore", "*.md\n");
    let v = a.run_in(&a.at("app"), &["handoff", "laptop"]).code(5);
    assert!(v["message"].as_str().unwrap().contains("ignore rule"), "{v}");
    assert_eq!(a.read("app/HANDOFF.md"), "mine");
}

#[test]
fn both_handoff_files_survive_a_conflict() {
    let (a, b) = two();
    a.write("app/a.txt", "1");
    a.run_in(&a.at("app"), &["handoff", "laptop", "--note", "one"]).ok();
    b.write("app/HANDOFF.md", "their own text");
    a.run_in(&a.at("app"), &["handoff", "laptop", "--note", "two"]).code(20);
    assert_eq!(b.read("app/HANDOFF.md"), "their own text");
    assert!(b.read("app/HANDOFF.from-desktop.md").contains("two"));
}
