// Rust test module that has a number of tests, each parsing

// First test should create a temporary directory, copy all files from the source directory (hard-coded for the test),
// run crate::main::run(source_dir), then leave space for the actual test

use std::fs;
use std::path::Path;
use tempfile::TempDir;

mod project;

use project::{Project, Status};

#[test]

// Cold build runs everything
fn simple_run() {
    // Create temporary directory
    let p = Project::new(
        r#"
rule file("1") {
  write_file("1", "write_file");
}
    "#,
    );

    let r = p.run("1");
    r.assert_ok();

    assert_eq!(r.status("./1"), Status::Ok);
    assert_eq!(p.read("1"), "write_file");
}

#[test]
fn skip_on_unchanged() {
    // Create temporary directory
    let p = Project::new(
        r#"
rule file("1") {
  write_file("1", "test");
}
    "#,
    );

    let r1 = p.run("1");
    r1.assert_ok();

    let r2 = p.run("1");
    r2.assert_ok();
    assert_eq!(r2.status("./1"), Status::Skipped);
}

#[test]
fn rerun_on_change() {
    // Create temporary directory
    let p = Project::new(
        r#"
rule file("1") {
  write_file("1", "test");
  write_file("sentinel", append = true, val = "." );
}
    "#,
    );

    let r1 = p.run("1");
    r1.assert_ok();

    // Modify file to trigger rebuild
    p.write("1", "toodeloo");

    // Target should be rebuilt
    let r2 = p.run("1");
    r2.assert_ok();

    assert_eq!(r2.status("./1"), Status::Ok);
    // Check that the file has been written to twice
    // - checks that the target has actually been rebuilt
    assert_eq!(p.read("sentinel"), "..");
}

#[test]
fn rerun_on_delete() {
    // Create temporary directory
    let p = Project::new(
        r#"
rule file("1") {
  write_file("1", "test");
  write_file("sentinel", append = true, val = "." );
}
    "#,
    );

    let r1 = p.run("1");
    r1.assert_ok();

    // Modify file to trigger rebuild
    p.rm("1");

    // Target should be rebuilt
    let r2 = p.run("1");
    r2.assert_ok();

    assert_eq!(r2.status("./1"), Status::Ok);
    // Check that the file has been written to twice
    // - checks that the target has actually been rebuilt
    assert_eq!(p.read("sentinel"), "..");
}

#[test]
fn rerun_on_rule_change() {
    // Create temporary directory
    let p = Project::new(r#" rule file("1") { write_file("1", "test");}"#);

    let r1 = p.run("1");
    r1.assert_ok();

    // Modify the rule to trigger re rebuild
    p.write(
        "Buildfile",
        r#" rule file("1") { write_file("1", "different");}"#,
    );

    // Target should be rebuilt
    let r2 = p.run("1");
    r2.assert_ok();

    assert_eq!(r2.status("./1"), Status::Ok);
    // Check that the file has been written to twice
    // - checks that the target has actually been rebuilt
}

#[test]
fn skip_run_on_noop_rule_change() {
    // Create temporary directory
    let p = Project::new(r#" rule file("1") { write_file("1", "test");}"#);

    let r1 = p.run("1");
    r1.assert_ok();

    // Modify the rule to trigger re rebuild
    p.write(
        "Buildfile",
        r#"
rule ./1 {
  write_file("1", "test");
}"#,
    );

    // Target should be rebuilt
    let r2 = p.run("1");
    r2.assert_ok();

    assert_eq!(r2.status("./1"), Status::Skipped);
}

#[test]
fn rerun_on_dep_changed() {
    // Create temporary directory
    let p = Project::new(
        r#"
rule ./1 {
  need(./dep);
  `cp -f dep 1`;
}
    "#,
    );

    p.write("dep", "v1");

    let r1 = p.run("1");
    r1.assert_ok();

    // Modify file to trigger rebuild
    p.write("dep", "toodeloo");

    // Target should be rebuilt
    let r2 = p.run("1");
    r2.assert_ok();
    assert_eq!(p.read("1"), "toodeloo");

    assert_eq!(r2.status("./1"), Status::Ok);
}

#[test]
fn transitive_dependency() {
    // Create temporary directory
    let p = Project::new(
        r#"
rule ./1 {
  need(./dep);
  `cp dep 1`
}

rule ./2 {
  need(./1);
  `cp 1 2`
}
    "#,
    );

    p.write("dep", "v1");

    let r1 = p.run("2");
    r1.assert_ok();
    assert_eq!(p.read("2"), "v1");

    // Modify file to trigger rebuild
    p.write("dep", "toodeloo");

    // Target should be rebuilt
    let r2 = p.run("2");
    r2.assert_ok();
    assert_eq!(p.read("2"), "toodeloo");

    assert_eq!(r2.status("./2"), Status::Ok);
}

// Check that a target runs even when one of its dependencies has
// already been rebuilt previously via another dependency chain
#[test]
fn shared_dependency() {
    // Create temporary directory
    let p = Project::new(
        r#"
rule ./1 {
  need(./dep);
  `cp -f dep 1`
}

rule ./2l {
  need(./1);
  `cp -f 1 2l`
}

rule ./2r {
  need(./1);
  `cp -f 1 2r`
}
    "#,
    );

    p.write("dep", "v1");

    let r1l = p.run("2l");
    r1l.assert_ok();
    assert_eq!(p.read("2l"), "v1");

    let r1r = p.run("2r");
    r1r.assert_ok();
    assert_eq!(p.read("2r"), "v1");

    // Modify file to trigger rebuild
    p.write("dep", "toodeloo");

    // Requesting the left dependency rebuilds 1
    let r2l = p.run("2l");
    r2l.assert_ok();
    assert_eq!(p.read("2l"), "toodeloo");

    // 1 is now already rebuilt, but 2r should still see that it has
    // changed
    let r2r = p.run("2r");
    r2r.assert_ok();
    assert_eq!(p.read("2r"), "toodeloo");

    // Check that 2r actually ran and wasn't skipped
    assert_eq!(r2r.status("./2r"), Status::Ok);
}
