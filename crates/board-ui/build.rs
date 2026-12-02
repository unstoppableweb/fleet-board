use std::{
    env,
    fmt::Write as _,
    fs, io,
    path::{Component, Path, PathBuf},
    process,
};

const FALLBACK_HTML: &[u8] = b"<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>fleet-board</title></head><body><h1>fleet-board</h1><p>The web UI is not built into this binary. Run <code>scripts/build-ui.sh</code> and rebuild.</p><p>Agents use the <code>board</code> CLI.</p></body></html>";

#[derive(Debug)]
struct FileAsset {
    url_path: String,
    disk_path: PathBuf,
}

fn run() -> io::Result<()> {
    println!("cargo:rerun-if-env-changed=BOARD_UI_DIST");
    let manifest_dir = env_path("CARGO_MANIFEST_DIR")?;
    let output_dir = env_path("OUT_DIR")?;
    let dist_dir =
        env::var_os("BOARD_UI_DIST").map_or_else(|| manifest_dir.join("web/dist"), PathBuf::from);
    let index_path = dist_dir.join("index.html");
    let dist_exists = dist_dir.is_dir();

    if dist_exists {
        println!("cargo:rerun-if-changed={}", dist_dir.display());
    }
    let (assets, is_built) = if index_path.is_file() {
        let mut assets = Vec::new();
        collect_assets(&dist_dir, &dist_dir, &mut assets)?;
        assets.sort_by(|left, right| left.url_path.cmp(&right.url_path));
        (assets, true)
    } else {
        if !dist_exists {
            println!(
                "cargo:rerun-if-changed={}",
                manifest_dir.join("web").display()
            );
        }
        (Vec::new(), false)
    };

    let source = generate(&assets, is_built)?;
    fs::write(output_dir.join("assets.rs"), source)
}

fn main() {
    if let Err(error) = run() {
        println!("cargo:warning=board-ui asset embedding failed: {error}");
        process::exit(1);
    }
}

fn env_path(name: &str) -> io::Result<PathBuf> {
    env::var_os(name).map(PathBuf::from).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("Cargo did not set the {name} environment variable"),
        )
    })
}

fn collect_assets(root: &Path, directory: &Path, assets: &mut Vec<FileAsset>) -> io::Result<()> {
    let mut paths = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort();

    for path in paths {
        let file_type = fs::symlink_metadata(&path)?.file_type();
        if file_type.is_dir() {
            collect_assets(root, &path, assets)?;
        } else if file_type.is_file() || (file_type.is_symlink() && fs::metadata(&path)?.is_file())
        {
            let relative = path
                .strip_prefix(root)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
            let url_path = relative
                .components()
                .map(|component| match component {
                    Component::Normal(part) => part.to_str().ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "UI asset path is not valid UTF-8",
                        )
                    }),
                    _ => Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "UI asset path contains a non-normal component",
                    )),
                })
                .collect::<io::Result<Vec<_>>>()?
                .join("/");
            assets.push(FileAsset {
                url_path,
                disk_path: fs::canonicalize(path)?,
            });
        }
    }
    Ok(())
}

fn generate(assets: &[FileAsset], is_built: bool) -> io::Result<String> {
    let mut source = format!(
        "const FALLBACK_HTML: &[u8] = b{:?};\nconst FALLBACK: Entry = Entry {{ path: \"index.html\", bytes: FALLBACK_HTML, content_type: \"text/html; charset=utf-8\", etag: {:?}, immutable: false }};\nstatic ASSETS: &[Entry] = &[\n",
        String::from_utf8_lossy(FALLBACK_HTML),
        etag(FALLBACK_HTML),
    );
    if !is_built {
        source.push_str("    FALLBACK,\n");
    }
    for asset in assets {
        let bytes = fs::read(&asset.disk_path)?;
        let etag = etag(&bytes);
        let content_type = content_type(&asset.url_path);
        let immutable = asset.url_path.starts_with("assets/");
        let _ = writeln!(
            source,
            "    Entry {{ path: {:?}, bytes: include_bytes!({:?}), content_type: {:?}, etag: {:?}, immutable: {immutable} }},",
            asset.url_path,
            asset.disk_path.to_string_lossy(),
            content_type,
            etag,
        );
    }
    source.push_str("];\n");
    let _ = writeln!(source, "const IS_BUILT: bool = {is_built};");
    Ok(source)
}

fn etag(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("\"{hash:016x}\"")
}

fn content_type(url_path: &str) -> &'static str {
    let extension = Path::new(url_path)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    match extension.to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        "webmanifest" => "application/manifest+json",
        _ => "application/octet-stream",
    }
}
