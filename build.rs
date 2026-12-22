//! Embed build provenance into the binary: git commit (when built inside a
//! checkout) and the build timestamp. Both surface in the admin version
//! panel so an operator can tell exactly what is running — essential when
//! the service can upgrade itself.
//!
use std::process::Command;

fn main() {
    build_api();
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    };
    println!("cargo:rerun-if-env-changed=TSV_BUILD_COMMIT");
    let commit = std::env::var("TSV_BUILD_COMMIT")
        .ok()
        .filter(|s| s.len() >= 12 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .or_else(|| git(&["rev-parse", "HEAD"]))
        .map(|s| s.chars().take(12).collect::<String>())
        .unwrap_or_else(|| "unknown".into());
    for name in ["HEAD", "packed-refs"]
        .into_iter()
        .chain(git(&["symbolic-ref", "-q", "HEAD"]).as_deref())
    {
        if let Some(path) = git(&["rev-parse", "--git-path", name]) {
            let path = std::path::Path::new(&path);
            if let Some(watch) = path.ancestors().find(|p| p.exists()) {
                println!("cargo:rerun-if-changed={}", watch.display());
            }
        }
    }
    println!("cargo:rustc-env=TSV_GIT_COMMIT={commit}");

    // Seconds-precision UTC is enough for provenance; reproducible-builder
    // friendly because it only ever goes into the version panel.
    let build_time = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=TSV_BUILD_TIME={build_time}");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=templates");
}

// Compile only repository-owned OpenAPI files. The browser never loads a remote spec.
fn build_api() {
    use serde_json::{json, Value};
    let read = |name: &str| -> Value {
        let path = format!("docs/{name}.openapi.yaml");
        println!("cargo:rerun-if-changed={path}");
        serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    };
    let mut spec = read("public");
    let ops = read("diagnostics");
    spec["info"]["title"] = json!("TokenSwitch Validator");
    for (kind, entries) in ops["components"].as_object().unwrap() {
        for (key, v) in entries.as_object().unwrap() {
            assert!(spec["components"][kind][key].is_null());
            spec["components"][kind][key] = v.clone();
        }
    }
    for (path, methods) in ops["paths"].as_object().unwrap() {
        for (method, op) in methods.as_object().unwrap() {
            let mut op = op.clone();
            op["security"] = ops["security"].clone();
            op["servers"] =
                json!([{"url":"http://127.0.0.1:8791","description":"Example private listener"}]);
            for (code, description) in [
                ("401", "授权无效"),
                ("403", "权限不足"),
                ("404", "对象不可见"),
                ("409", "目标、任务或幂等键冲突"),
                ("422", "请求参数不支持"),
                ("429", "调用频率、预算或冷却限制"),
                ("503", "维护中或队列已满"),
            ] {
                op["responses"][code] = json!({"description":description,"content":ops["components"]["responses"]["Error"]["content"]});
            }
            spec["paths"][format!("/api/ops/v1{path}")][method] = op;
        }
    }
    let mut ids = std::collections::HashSet::new();
    for (path, methods) in spec["paths"].as_object().unwrap() {
        assert!(path.starts_with('/') && !path.contains("//") && !path.contains(".."));
        for (method, op) in methods.as_object().unwrap() {
            assert!(matches!(method.as_str(), "get" | "post"));
            let mut slots = path
                .split('/')
                .filter(|v| v.starts_with('{'))
                .collect::<std::collections::HashSet<_>>();
            for param in op["parameters"].as_array().into_iter().flatten() {
                let param = param["$ref"]
                    .as_str()
                    .map(|r| spec.pointer(&r[1..]).unwrap())
                    .unwrap_or(param);
                if param["in"] == "path" {
                    let slot = format!("{{{}}}", param["name"].as_str().unwrap());
                    assert!(
                        param["required"] == true && slots.remove(slot.as_str()),
                        "unexpected {slot} in {path}"
                    );
                }
            }
            assert!(slots.is_empty(), "missing path parameters for {path}");
            assert!(ids.insert(op["operationId"].as_str().unwrap()));
            assert!(op["summary"].is_string() && op["tags"][0].is_string());
        }
    }
    fn validate(root: &Value, node: &Value) {
        match node {
            Value::Object(map) => {
                for (k, v) in map {
                    if k == "$ref" {
                        assert!(
                            root.pointer(v.as_str().unwrap().strip_prefix('#').unwrap())
                                .is_some(),
                            "missing {v}"
                        );
                    }
                    validate(root, v)
                }
            }
            Value::Array(items) => items.iter().for_each(|v| validate(root, v)),
            _ => {}
        }
    }
    validate(&spec, &spec);
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(
        out.join("console.json"),
        serde_json::to_vec_pretty(&spec).unwrap(),
    )
    .unwrap();
    std::fs::write(
        out.join("console.yaml"),
        serde_yaml::to_string(&spec).unwrap(),
    )
    .unwrap();
}
