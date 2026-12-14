use std::{collections::BTreeMap, env, fs, io, path::Path};

pub fn shared_cache_env(cache_root: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut vars = BTreeMap::new();
    let root = std::path::absolute(cache_root)?;
    for (key, dir) in [
        ("SCCACHE_DIR", "sccache"),
        ("CARGO_HOME", "cargo"),
        ("PNPM_STORE_DIR", "pnpm"),
        ("UV_CACHE_DIR", "uv"),
        ("PIP_CACHE_DIR", "pip"),
        ("npm_config_cache", "npm"),
    ] {
        let path = root.join(dir);
        let value = path.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "cache path must be UTF-8")
        })?;
        fs::create_dir_all(&path)?;
        vars.insert(key.into(), value.into());
    }
    if env::var_os("PATH").is_some_and(|paths| {
        env::split_paths(&paths).any(|dir| {
            let Ok(meta) = dir.join("sccache").metadata() else {
                return false;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 == 0 {
                    return false;
                }
            }
            meta.is_file()
        })
    }) {
        vars.insert("RUSTC_WRAPPER".into(), "sccache".into());
    }
    Ok(vars)
}
