//! Finds and loads the OpenXR runtime (SteamVR, Monado, ...), as the
//! Khronos loader does, which neither SteamOS nor oriel's builds bring along.
//! API layers are not loaded.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use openxr::sys;

/// SteamVR on the Steam Frame, when nothing says what the runtime is.
const STEAM_FRAME: &str = "/opt/steamvr/steamxr_linuxarm64.json";

const LOADER_INFO: u32 = 1;
const RUNTIME_REQUEST: u32 = 3;

/// `XrNegotiateLoaderInfo`.
#[repr(C)]
struct NegotiateLoaderInfo {
    struct_type: u32,
    struct_version: u32,
    struct_size: usize,
    min_interface_version: u32,
    max_interface_version: u32,
    min_api_version: openxr::Version,
    max_api_version: openxr::Version,
}

/// `XrNegotiateRuntimeRequest`.
#[repr(C)]
struct NegotiateRuntimeRequest {
    struct_type: u32,
    struct_version: u32,
    struct_size: usize,
    runtime_interface_version: u32,
    runtime_api_version: openxr::Version,
    get_instance_proc_addr: Option<sys::pfn::GetInstanceProcAddr>,
}

/// Where the runtime's manifest may be, best first.
fn manifests(env: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    if let Some(path) = env("XR_RUNTIME_JSON").filter(|p| !p.is_empty()) {
        return vec![path.into()];
    }
    let mut dirs = Vec::new();
    let home = env("HOME").map(PathBuf::from);
    dirs.extend(
        env("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".config"))),
    );
    let list = env("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into());
    dirs.extend(std::env::split_paths(&list));
    dirs.push("/etc".into());
    dirs.extend(
        env("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".local/share"))),
    );
    let list = env("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dirs.extend(std::env::split_paths(&list));
    let mut out = Vec::new();
    for dir in dirs {
        let dir = dir.join("openxr/1");
        out.push(dir.join(format!("active_runtime.{}.json", std::env::consts::ARCH)));
        out.push(dir.join("active_runtime.json"));
    }
    out.push(STEAM_FRAME.into());
    out
}

/// The library a manifest names.
fn library(manifest: &Path) -> Result<PathBuf> {
    let text = std::fs::read_to_string(manifest)?;
    let json: serde_json::Value = serde_json::from_str(&text).context("not JSON")?;
    let path = json["runtime"]["library_path"]
        .as_str()
        .context("names no library")?;
    // Relative to the manifest; a bare name is looked up like any library.
    Ok(if path.contains('/') {
        let manifest = manifest.canonicalize()?;
        manifest.parent().unwrap_or(Path::new("/")).join(path)
    } else {
        path.into()
    })
}

/// The runtime's entry points. It stays loaded.
pub fn load() -> Result<openxr::Entry> {
    let candidates = manifests(|name| std::env::var_os(name));
    let Some(manifest) = candidates.iter().find(|p| p.exists()) else {
        bail!(
            "no VR runtime found. Start SteamVR (or another OpenXR runtime), and make it the \
             active OpenXR runtime in its settings"
        );
    };
    load_from(manifest).with_context(|| format!("load the VR runtime of {}", manifest.display()))
}

fn load_from(manifest: &Path) -> Result<openxr::Entry> {
    let path = library(manifest)?;
    tracing::info!(runtime = %path.display(), "loading the OpenXR runtime");
    // SAFETY: the library is an OpenXR runtime, by its manifest; it is
    // never unloaded, and called as the loader interface says.
    unsafe {
        let library = libloading::Library::new(&path)?;
        let negotiate: libloading::Symbol<
            unsafe extern "system" fn(
                *const NegotiateLoaderInfo,
                *mut NegotiateRuntimeRequest,
            ) -> sys::Result,
        > = library.get(b"xrNegotiateLoaderRuntimeInterface\0")?;
        let info = NegotiateLoaderInfo {
            struct_type: LOADER_INFO,
            struct_version: 1,
            struct_size: size_of::<NegotiateLoaderInfo>(),
            min_interface_version: 1,
            max_interface_version: 1,
            min_api_version: openxr::Version::new(1, 0, 0),
            max_api_version: openxr::Version::new(1, 0x3ff, 0xfff),
        };
        let mut request = NegotiateRuntimeRequest {
            struct_type: RUNTIME_REQUEST,
            struct_version: 1,
            struct_size: size_of::<NegotiateRuntimeRequest>(),
            runtime_interface_version: 0,
            runtime_api_version: openxr::Version::new(0, 0, 0),
            get_instance_proc_addr: None,
        };
        let result = negotiate(&info, &mut request);
        if result != sys::Result::SUCCESS {
            bail!("it refuses this program ({result})");
        }
        let get = request
            .get_instance_proc_addr
            .context("it has no entry point")?;
        let entry = openxr::Entry::from_get_instance_proc_addr(get, &())?;
        std::mem::forget(library);
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_where_the_loader_does() {
        let env = |vars: &'static [(&str, &str)]| {
            move |name: &str| {
                vars.iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let list = manifests(env(&[("HOME", "/home/sam")]));
        let has = |p: &str| list.iter().position(|l| l == Path::new(p));
        let user = has("/home/sam/.config/openxr/1/active_runtime.json").unwrap();
        let system = has("/etc/xdg/openxr/1/active_runtime.json").unwrap();
        let shared = has("/usr/share/openxr/1/active_runtime.json").unwrap();
        assert!(user < system && system < shared);
        assert_eq!(list.last().unwrap(), Path::new(STEAM_FRAME));
        assert_eq!(
            manifests(env(&[
                ("HOME", "/home/sam"),
                ("XR_RUNTIME_JSON", "/x.json")
            ])),
            [Path::new("/x.json")]
        );
    }
}
