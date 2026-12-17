use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let dist_dir = manifest_dir.join("../../web/dist");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    let files = [
        ("EMBEDDED_INDEX_HTML", "index.html", "<!doctype html><html><body><p>ENGRAM frontend not built. Run <code>cd web &amp;&amp; npm run build</code>.</p></body></html>"),
        ("EMBEDDED_STYLES_CSS", "assets/styles.css", ""),
        ("EMBEDDED_APP_JS", "assets/app.js", ""),
    ];

    let mut code = String::new();
    for (const_name, rel_path, fallback) in files {
        let full = dist_dir.join(rel_path);
        println!("cargo:rerun-if-changed={}", full.display());
        if full.exists() {
            let abs = fs::canonicalize(&full).unwrap_or(full);
            let abs_str = abs.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
            code.push_str(&format!(
                "const {const_name}: &str = include_str!(\"{abs_str}\");\n"
            ));
        } else {
            let escaped = fallback.replace('\\', "\\\\").replace('"', "\\\"");
            code.push_str(&format!("const {const_name}: &str = \"{escaped}\";\n"));
        }
    }

    fs::write(out_dir.join("embedded_web.rs"), code).unwrap();
}
