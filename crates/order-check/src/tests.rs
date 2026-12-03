use super::{check_source, rust_files};

#[test]
fn a_catch_all_arm_stays_last() {
    let source = "fn f(x: u8) { match x { 2 => (), 10 => (), _ => () } }";
    assert_eq!(findings(source), Vec::<String>::new());
}

#[test]
fn an_impl_comes_right_after_its_type() {
    let source = "struct A; impl A {} impl std::fmt::Display for A {} struct B; impl B {}";
    assert_eq!(findings(source), Vec::<String>::new());
    let source = "struct A; struct B; impl B {} impl A {}";
    assert_eq!(
        findings(source),
        ["t.rs:1: `B` (line 1) is out of order: `impl A` (line 1) comes here"]
    );
}

#[test]
fn arguments_are_sorted() {
    let source = "struct S;\nimpl S {\n    fn f(&self, _a: u8, mut b: u8) {}\n}";
    assert_eq!(findings(source), Vec::<String>::new());
    let source = "fn f(\n    b: u8,\n    a: u8,\n) {}";
    assert_eq!(
        findings(source),
        ["t.rs:3: argument `a` of `f` comes before `b`"]
    );
    let source = "trait T {\n    fn f(&self, b: u8, a: u8);\n}";
    assert_eq!(
        findings(source),
        ["t.rs:2: argument `a` of `f` comes before `b`"]
    );
}

#[test]
fn arms_that_can_overlap_keep_their_order() {
    let guarded =
        "fn f(x: Option<u8>) { match x { Some(n) if n > 1 => (), None => (), Some(_) => () } }";
    assert_eq!(findings(guarded), Vec::<String>::new());
    let same_head = "fn f(x: Option<Option<u8>>) { match x { Some(None) => (), Some(Some(_)) => (), None => () } }";
    assert_eq!(findings(same_head), Vec::<String>::new());
}

#[test]
fn derived_comparisons_keep_the_business_order() {
    let source = "#[derive(PartialEq, PartialOrd)]\nenum Rank { Jack, Queen, King }";
    assert_eq!(findings(source), Vec::<String>::new());
}

/// The findings in `source`, as the file `t.rs`.
fn findings(source: &str) -> Vec<String> {
    check_source("t.rs", source)
}

#[test]
fn groups_come_in_order() {
    let source = "use std::fmt;\nconst A: u8 = 1;\ntype B = u8;\nstruct C;\nfn d() {}\n\
                  #[cfg(test)]\nmod tests {}";
    assert_eq!(findings(source), Vec::<String>::new());
    let source = "fn d() {}\nstruct C;";
    assert_eq!(
        findings(source),
        ["t.rs:1: `d` (line 1) is out of order: `C` (line 2) comes here"]
    );
}

#[test]
fn match_arms_are_sorted() {
    let source = "enum E { A, B }\nfn f(e: E) {\n    match e {\n        E::B => (),\n        E::A => (),\n    }\n}";
    assert_eq!(
        findings(source),
        ["t.rs:5: match arm `E::A` comes before `E::B`"]
    );
}

#[test]
fn names_are_sorted_in_each_part() {
    let source = "pub fn b() {}\nfn a() {}";
    assert_eq!(findings(source), Vec::<String>::new());
    let source = "fn b() {}\nfn a() {}";
    assert_eq!(
        findings(source),
        ["t.rs:1: `b` (line 1) is out of order: `a` (line 2) comes here"]
    );
}

#[test]
fn positional_arguments_keep_their_order() {
    // A trait sets them, or D-Bus reads them by position.
    let source = "struct S;\n\
                  #[zbus::interface(name = \"x\")]\nimpl S {\n    fn g(&self, b: u8, a: u8) {}\n}\n\
                  impl T for S {\n    fn f(&self, b: u8, a: u8) {}\n}\n\
                  impl std::ops::Add<u8> for S {\n    type Output = u8;\n    fn add(self, z: u8) -> u8 { z }\n}\n\
                  #[proxy(interface = \"x\")]\ntrait Z {\n    fn h(&self, b: u8, a: u8);\n}";
    assert_eq!(findings(source), Vec::<String>::new());
}

#[test]
fn rust_files_are_found_in_sub_folders() {
    let dir = std::env::temp_dir().join(format!("order-check-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("a/b")).unwrap();
    std::fs::write(dir.join("a/b/c.rs"), "").unwrap();
    std::fs::write(dir.join("a/notes.md"), "").unwrap();
    let files = rust_files(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(files, [dir.join("a/b/c.rs").display().to_string()]);
}

#[test]
fn struct_fields_and_literals_are_sorted() {
    let source = "struct S {\n    b: u8,\n    a: u8,\n}";
    assert_eq!(findings(source), ["t.rs:3: field `a` comes before `b`"]);
    let source = "struct S { a: u8, b: u8 }\nfn f() -> S {\n    S { b: 1, a: 2 }\n}";
    assert_eq!(findings(source), ["t.rs:3: field `a` comes before `b`"]);
}

#[test]
fn unparsable_files_are_reported() {
    assert_eq!(
        findings("fn ("),
        ["t.rs:1: cannot parse: cannot parse string into token stream"]
    );
}

#[test]
fn variants_are_sorted() {
    let source = "enum E {\n    B,\n    A,\n}";
    assert_eq!(findings(source), ["t.rs:3: variant `A` comes before `B`"]);
}
