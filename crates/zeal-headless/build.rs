//! Embeds the UI that trunk built, `ui/dist` or `$ZEAL_WEB_DIST`, for the website on Linux
//! (src/web/embed.rs's rules). Without one, the website serves a placeholder page, as it does
//! for a `ui/dist` that breaks the rules: only a UI that `$ZEAL_WEB_DIST` names fails the build.

#[path = "src/web/embed.rs"]
mod embed;

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

fn main() {
    println!("cargo:rerun-if-env-changed=ZEAL_WEB_DIST");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    // `$ZEAL_WEB_DIST` is absolute, or relative to the checkout's root.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let given = std::env::var_os("ZEAL_WEB_DIST").filter(|dist| !dist.is_empty());
    let dist = root.join(given.as_deref().unwrap_or(OsStr::new("ui/dist")));
    // A UI given must be there. `ui/` is in every checkout, so watching it does not run this
    // again at each build.
    let found = given.is_some() || dist.is_dir();
    let watched = if found { dist.clone() } else { root.join("ui") };
    println!("cargo:rerun-if-changed={}", watched.display());
    let linux = std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "linux");
    let warning = "cargo:warning=the website serves a placeholder page:";
    if linux && !found {
        println!("{warning} no UI at {}", dist.display());
    }
    let mut embedded = embed::table((linux && found).then_some(dist.as_path()), &out);
    // A `ui/dist` that breaks the rules only warns: `trunk serve` leaves one, with a second
    // inline script, its reload.
    if let (Err(err), None) = (&embedded, &given) {
        println!("{warning} {err} (run `trunk build --release` in ui/)");
        embedded = embed::table(None, &out);
    }
    if let Err(err) = embedded {
        panic!("the website's UI: {err}");
    }
}
