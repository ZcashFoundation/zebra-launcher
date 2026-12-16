//! The rules by which build.rs embeds the UI (docs/HEADLESS.md, "The website"). build.rs
//! includes this file, and its tests run with the crate's.

use std::{io::Write as _, path::Path};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};

/// The types served, with their MIME type and whether they are embedded as gzip -9 only. Any
/// other extension fails the build.
const TYPES: [(&str, &str, bool); 5] = [
    ("html", "text/html; charset=utf-8", false),
    ("js", "text/javascript; charset=utf-8", true),
    ("wasm", "application/wasm", true),
    ("css", "text/css; charset=utf-8", true),
    ("png", "image/png", false),
];
/// The page served when the build found no UI.
const PLACEHOLDER: &str = "<!doctype html><title>Zeal</title><p>This zeal-headless was built \
                           without its UI: build ui/ with trunk, then zeal-headless again.";

/// Writes `assets.rs` to `out`, an `Assets` expression for the files in `dist`, or for the
/// placeholder page without one, with each body in a file of its own there. Returns it.
pub fn table(dist: Option<&Path>, out: &Path) -> Result<String, String> {
    let mut files = Vec::new();
    match dist {
        Some(dist) => walk(dist, "", &mut files)?,
        None => files.push(("/index.html".into(), PLACEHOLDER.into())),
    }
    files.sort();
    let (mut list, mut build, mut loader) = (String::new(), Sha256::new(), None);
    for (at, (path, mut body)) in files.into_iter().enumerate() {
        let ext = path.rsplit_once('.').map_or("", |(_, ext)| ext);
        let refused = || format!("{path}: only html, js, wasm, css and png are served");
        let &(_, mime, gzip) = TYPES.iter().find(|(e, ..)| *e == ext).ok_or_else(refused)?;
        if path == "/index.html" && dist.is_some() {
            (body, loader) = index(&body).map(|(page, hash)| (page, Some(hash)))?;
        }
        if gzip {
            let mut gz = GzEncoder::new(Vec::new(), Compression::best());
            body = (gz.write_all(&body).and_then(|()| gz.finish())).map_err(|e| e.to_string())?;
        }
        let file = out.join(format!("asset-{at}"));
        std::fs::write(&file, &body).map_err(|err| format!("{}: {err}", file.display()))?;
        let hash = format!("{:x}", Sha256::digest(&body));
        let etag = format!("\"{}{}\"", &hash[..16], if gzip { "-gz" } else { "" });
        build.update(format!("{path} {etag}\n"));
        let cache = match ext {
            _ if hashed(&path) => "public, max-age=31536000, immutable",
            "png" => "max-age=86400",
            _ => "no-cache",
        };
        let body = file.display().to_string();
        list.push_str(&format!("Asset {{ path: {path:?}, mime: {mime:?}, body: include_bytes!({body:?}), etag: {etag:?}, gzip: {gzip}, cache: {cache:?} }},\n"));
    }
    if dist.is_some() && loader.is_none() {
        return Err("the UI has no index.html".into());
    }
    let build = dist.map(|_| format!("{:x}", build.finalize())[..16].to_string());
    let script = loader.map_or(String::new(), |hash| format!(" 'sha256-{hash}'"));
    let csp = format!(
        "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'{script}; style-src 'self' \
         'unsafe-inline'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; \
         form-action 'none'; frame-ancestors 'none'"
    );
    let table = format!("Assets {{ build: {build:?}, csp: {csp:?}, list: &[\n{list}] }}");
    let file = out.join("assets.rs");
    std::fs::write(&file, &table).map_err(|err| format!("{}: {err}", file.display()))?;
    Ok(table)
}

/// Each regular file under `dir` as its served path, `prefix` and its name, and its bytes,
/// skipping the names that start with a dot. A symlink or another kind of file is refused.
fn walk(dir: &Path, prefix: &str, files: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
    let err = |err: std::io::Error| format!("{}: {err}", dir.display());
    for entry in std::fs::read_dir(dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let (path, kind) = (format!("{prefix}/{name}"), entry.file_type().map_err(err)?);
        match () {
            () if name.starts_with('.') => {}
            () if kind.is_dir() => walk(&entry.path(), &path, files)?,
            () if kind.is_file() => files.push((path, std::fs::read(entry.path()).map_err(err)?)),
            () => return Err(format!("{path}: a symlink or not a regular file")),
        }
    }
    Ok(())
}

/// trunk's index with `<meta name="zeal-web">` after its `<head>`, and the CSP hash of its one
/// inline script, the loader.
fn index(page: &[u8]) -> Result<(Vec<u8>, String), String> {
    let page = std::str::from_utf8(page).map_err(|_| "index.html is not UTF-8")?;
    let mut inline = Vec::new();
    for tag in page.split("<script").skip(1) {
        let (attrs, rest) = tag.split_once('>').unwrap_or((tag, ""));
        if !attrs.contains("src=") {
            inline.push(rest.split_once("</script>").map_or(rest, |(s, _)| s));
        }
    }
    let [loader] = inline[..] else {
        let found = inline.len();
        return Err(format!("index.html has {found} inline scripts, not 1"));
    };
    let head = page.find("<head>").ok_or("index.html has no <head>")? + "<head>".len();
    let meta = "<meta name=\"zeal-web\" content=\"1\">";
    let page = format!("{}{meta}{}", &page[..head], &page[head..]);
    Ok((page.into_bytes(), STANDARD.encode(Sha256::digest(loader))))
}

/// Whether trunk named the file by its content: `-` and its hash before the extension or `_bg`.
/// trunk prints the hash, a u64, in hex without leading zeros: 12 to 16 digits are taken.
fn hashed(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.strip_suffix("_bg").unwrap_or(stem);
    let hash = stem.rsplit_once('-').map_or("", |(_, hash)| hash);
    (12..=16).contains(&hash.len()) && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Read as _, os::unix::fs::symlink, process::Command};

    use flate2::read::GzDecoder;

    use super::*;

    const LOADER: &str = "\nimport init from '/ui-0123456789abcdef.js';\nawait init();\n";

    /// A UI folder as trunk writes one, with its lock file, and a dot-directory holding a file
    /// the build would refuse. `index` is the index's head after its `<head>`.
    fn dist(index: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let page = format!("<!doctype html><html><head>{index}</head><body></body></html>");
        for (name, body) in [
            ("index.html", page.as_bytes()),
            ("ui-0123456789abcdef.js", b"export default 1;"),
            ("ui-9e22d1a572e2a50_bg.wasm", b"\0asm"),
            ("styles-56b030755d98ec62.css", b"body {}"),
            ("plain.css", b"p {}"),
            ("snippets/ui-0123456789abcdef/inline0.js", b"1"),
            ("64x64.png", b"png"),
            (".trunk-lock", b""),
            (".stage/x.txt", b"staged"),
        ] {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().expect("a parent")).expect("a folder");
            fs::write(path, body).expect("a file");
        }
        dir
    }

    fn trunk() -> tempfile::TempDir {
        dist(&format!(
            "<link rel=\"modulepreload\" href=\"/ui-0123456789abcdef.js\">\
             <script src=\"/elsewhere.js\"></script>\n<script type=\"module\">{LOADER}</script>"
        ))
    }

    /// `dist` embedded, its bodies written to its `.out`, which the next embedding skips.
    fn embed(dist: &Path) -> Result<String, String> {
        let out = dist.join(".out");
        fs::create_dir_all(&out).expect("a folder");
        table(Some(dist), &out)
    }

    /// The body an asset's line in `table` includes.
    fn body(line: &str) -> Vec<u8> {
        let path = line
            .split("include_bytes!(\"")
            .nth(1)
            .and_then(|p| p.split('"').next());
        fs::read(path.expect("a body")).expect("the body was written")
    }

    #[test]
    fn a_ui_is_embedded_by_the_rules() {
        let dir = trunk();
        let table = embed(dir.path()).expect("the UI is embedded");
        let line = |path: &str| {
            let line = table
                .lines()
                .find(|l| l.contains(&format!("path: {path:?},")));
            line.unwrap_or_else(|| panic!("{path} in {table}"))
        };
        // Only the names trunk hashed are immutable, `_bg.wasm` included; only js, wasm and css
        // are gzip.
        for (path, gzip, cache) in [
            (
                "/ui-0123456789abcdef.js",
                true,
                "public, max-age=31536000, immutable",
            ),
            (
                "/ui-9e22d1a572e2a50_bg.wasm",
                true,
                "public, max-age=31536000, immutable",
            ),
            (
                "/styles-56b030755d98ec62.css",
                true,
                "public, max-age=31536000, immutable",
            ),
            ("/plain.css", true, "no-cache"),
            ("/snippets/ui-0123456789abcdef/inline0.js", true, "no-cache"),
            ("/index.html", false, "no-cache"),
            ("/64x64.png", false, "max-age=86400"),
        ] {
            let line = line(path);
            assert!(
                line.contains(&format!("gzip: {gzip}, cache: {cache:?} }}")),
                "{line}"
            );
            assert_eq!(line.contains("-gz\\\""), gzip, "{line}");
        }
        assert_eq!(table.matches("Asset {").count(), 7, "no dotfile: {table}");
        let mut wasm = Vec::new();
        let gz = body(line("/ui-9e22d1a572e2a50_bg.wasm"));
        GzDecoder::new(&gz[..])
            .read_to_end(&mut wasm)
            .expect("gzip");
        assert_eq!(wasm, b"\0asm");
        assert_eq!(body(line("/64x64.png")), b"png");

        // The index gets the meta, and the CSP its loader's hash and no other script's.
        let index = String::from_utf8(body(line("/index.html"))).expect("UTF-8");
        assert!(
            index.starts_with(
                "<!doctype html><html><head><meta name=\"zeal-web\" content=\"1\"><link"
            ),
            "{index}"
        );
        let hash = STANDARD.encode(Sha256::digest(LOADER));
        let script = format!("script-src 'self' 'wasm-unsafe-eval' 'sha256-{hash}';");
        assert!(table.contains(&script), "{table}");
        let build = table.split("build: Some(\"").nth(1).map(|b| &b[..17]);
        let hex = |b: &str| b.bytes().all(|b| b.is_ascii_hexdigit());
        assert!(
            build.is_some_and(|b| b.ends_with('"') && hex(&b[..16])),
            "{table}"
        );
    }

    #[test]
    fn without_a_ui_the_placeholder_page_has_no_build_and_no_script() {
        let out = tempfile::tempdir().expect("a temporary directory");
        let table = table(None, out.path()).expect("the placeholder");
        assert!(table.starts_with("Assets { build: None, csp: \"default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src"), "{table}");
        assert_eq!(table.matches("Asset {").count(), 1, "{table}");
    }

    #[test]
    fn a_symlink_a_fifo_another_type_or_not_one_loader_fails_the_build() {
        let fresh = || {
            let dir = trunk();
            assert!(embed(dir.path()).is_ok());
            dir
        };
        let dir = fresh();
        symlink("ui-0123456789abcdef.js", dir.path().join("link.js")).expect("a symlink");
        assert_eq!(
            embed(dir.path()),
            Err("/link.js: a symlink or not a regular file".into())
        );

        let dir = fresh();
        let fifo = Command::new("mkfifo")
            .arg(dir.path().join("snippets/pipe.js"))
            .status();
        assert!(fifo.expect("mkfifo runs").success());
        let refused = "/snippets/pipe.js: a symlink or not a regular file";
        assert_eq!(embed(dir.path()), Err(refused.into()));

        let dir = fresh();
        fs::write(dir.path().join("x.txt"), "text").expect("a file");
        let refused = "/x.txt: only html, js, wasm, css and png are served";
        assert_eq!(embed(dir.path()), Err(refused.into()));

        let dir = fresh();
        fs::remove_file(dir.path().join("index.html")).expect("removed");
        assert_eq!(embed(dir.path()), Err("the UI has no index.html".into()));

        let script = format!("<script type=\"module\">{LOADER}</script>");
        for (head, found) in [
            ("<script src=\"/x.js\"></script>".to_string(), 0),
            (script.repeat(2), 2),
        ] {
            let refused = format!("index.html has {found} inline scripts, not 1");
            assert_eq!(embed(dist(&head).path()), Err(refused));
        }
    }
}
