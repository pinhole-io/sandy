use super::*;

#[test]
fn parse_no_block() {
    assert!(parse_js_script_dependencies("console.log(1)\n")
        .unwrap()
        .is_empty());
}

#[test]
fn parse_empty_deps() {
    let src = r#"// /// script
// dependencies = []
// ///
console.log(1)
"#;
    assert!(parse_js_script_dependencies(src).unwrap().is_empty());
}

#[test]
fn parse_deps_and_shebang() {
    let src = r#"#!/usr/bin/env node
// /// script
// dependencies = ["lodash", "zod@3"]
// ///
import _ from "lodash";
"#;
    assert_eq!(
        parse_js_script_dependencies(src).unwrap(),
        vec!["lodash".to_string(), "zod@3".to_string()]
    );
}

#[test]
fn parse_multiline_deps() {
    let src = r#"// /// script
// dependencies = [
//     "ms",
// ]
// ///
console.log(1)
"#;
    assert_eq!(
        parse_js_script_dependencies(src).unwrap(),
        vec!["ms".to_string()]
    );
}

#[test]
fn execute_console_log_when_node_available() {
    if !JsExecutionService::node_available() {
        return;
    }
    let svc = JsExecutionService::new();
    let result = svc
        .execute_code("console.log('hello-sandy-js')")
        .expect("node exec");
    assert_eq!(result.exit_code, 0);
    assert!(result.stdout.contains("hello-sandy-js"));
}

#[test]
fn execute_relative_script_path_when_node_available() {
    if !JsExecutionService::node_available() {
        return;
    }
    let rel = PathBuf::from("target/sandy-js-rel-test.js");
    std::fs::create_dir_all("target").unwrap();
    std::fs::write(&rel, "console.log('from-file')\n").unwrap();
    let svc = JsExecutionService::new();
    let result = svc.execute_script(&rel).expect("node script");
    let _ = std::fs::remove_file(&rel);
    assert_eq!(result.exit_code, 0);
    assert!(result.stdout.contains("from-file"));
}
