use super::*;
use serde_json::json;

#[test]
fn directory_path_schema_documents_executable_root_and_nested_paths() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("src/tools")).unwrap();
    for spec in tool_specs(false)
        .into_iter()
        .filter(|spec| matches!(spec.name.as_str(), "list_directory" | "search_file_content"))
    {
        let schema = crate::adapter::schema_for(&spec).parameters_json_schema;
        let path_schema = &schema["properties"]["path"];
        let help = path_schema["description"].as_str().unwrap();
        assert!(help.contains("\".\""), "{help}");
        assert!(help.contains("\"\""), "{help}");
        assert!(help.contains("symlink"), "{help}");
        assert!(help.contains(".."), "{help}");
        let validator = jsonschema::validator_for(&schema).unwrap();
        for path in [".", "", "src/tools"] {
            let mut args = json!({"path": path});
            if spec.name == "search_file_content" {
                args["pattern"] = json!("needle");
            }
            assert!(validator.is_valid(&args), "{}: {args}", spec.name);
            let (ok, body) = run(d.path(), &spec.name, args);
            assert!(ok, "{} {path:?}: {body}", spec.name);
        }
        assert!(!validator.is_valid(&json!({"path": 1})));
        if spec.name == "list_directory" {
            assert!(!validator.is_valid(&json!({})));
        }
    }
}
