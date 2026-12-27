// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
use proc_macro::TokenStream;
use quote::quote;
use syn::{DeriveInput, LitStr, parse_macro_input};

/// Derive `Config` for a `serde::Deserialize` struct.
///
/// Loads an INI file: keys in the `[default]` section (or flat keys with no
/// section header) are read, and a runmode section overrides them — the mode
/// comes from the `BEE_RUNMODE` environment variable, else the `runmode` key
/// in `[default]` (e.g. `runmode = prod` overlays `[prod]`).
///
/// `#[config(crate = "path")]` replaces the default `bee_config` path, for
/// crates that reach the config crate through a re-export (e.g.
/// `#[config(crate = "bee_rust::bee_config")]`).
#[proc_macro_derive(Config, attributes(config))]
pub fn derive_config(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let name = &input.ident;
    let cfg = match parse_crate_path(&input) {
        Ok(path) => path.unwrap_or_else(|| syn::parse_quote!(bee_config)),
        Err(error) => return error.to_compile_error().into(),
    };

    let expanded = quote! {
        impl #cfg::ConfigSource for #name {
            fn load<P: AsRef<std::path::Path>>(path: P) -> Result<Self, #cfg::ConfigError> {
                let path = path.as_ref();
                let content = std::fs::read_to_string(path)
                    .map_err(#cfg::ConfigError::from)?;
                let sections = #cfg::ini::IniParser::parse(&content);
                let default = sections
                    .get("default")
                    .ok_or_else(|| #cfg::ConfigError::MissingKey("default section".into()))?;

                // Overlay the runmode section: BEE_RUNMODE wins, else the
                // `runmode` key in [default] (Beego-style [dev]/[prod]).
                let runmode = std::env::var("BEE_RUNMODE")
                    .ok()
                    .filter(|mode| !mode.is_empty())
                    .or_else(|| default.get("runmode").cloned().filter(|mode| !mode.is_empty()));
                let mut merged = default.clone();
                if let Some(mode) = runmode {
                    if let Some(section) = sections.get(&mode) {
                        for (key, value) in section {
                            merged.insert(key.clone(), value.clone());
                        }
                    }
                }

                // Build a serde_json::Map, parsing each value as JSON so that
                // numbers, booleans, and null are coerced to their proper types.
                // Values that are not valid JSON (e.g. bare strings like "dev"
                // or "localhost") are treated as JSON strings. If a value
                // contains a typo (e.g. "8o8o" for a port number) it will be
                // stored as a string and produce a clear deserialization error
                // from serde_json::from_value below.
                use #cfg::__private::serde_json as json;
                let mut map = json::Map::new();
                for (k, v) in &merged {
                    let val: json::Value = json::from_str(v)
                        .unwrap_or_else(|_| json::Value::String(v.clone()));
                    map.insert(k.clone(), val);
                }
                let json_value = json::Value::Object(map);

                let cfg: Self = json::from_value(json_value)
                    .map_err(|e| #cfg::ConfigError::Deserialize(e.to_string()))?;
                #cfg::paths::record::<Self>(path)?;
                Ok(cfg)
            }

            fn reload(&mut self) -> Result<(), #cfg::ConfigError> {
                let path = #cfg::paths::path_of::<Self>()?;
                // Retry: an editor writing in place leaves the file truncated
                // behind the change event, and the writer may be slow (or the
                // machine loaded) — so retry until a deadline, not a fixed
                // attempt count. A fixed 3x20ms window loses the race on a
                // busy box. 1s (was 200ms = ~20x a local editor's rewrite):
                // the smaller window still lost the race on a loaded CI
                // runner, where the writer thread got starved for >200ms and
                // reload surfaced MissingKey (run 38841315418).
                let deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(1000);
                let mut last_err = None;
                loop {
                    match Self::load(&path) {
                        Ok(cfg) => {
                            *self = cfg;
                            return Ok(());
                        }
                        Err(e) => last_err = Some(e),
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(last_err.unwrap());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }

            fn watch(&self) -> Result<(), #cfg::ConfigError> {
                let path = #cfg::paths::path_of::<Self>()?;
                #cfg::paths::watch_path(&path)
            }
        }
    };

    TokenStream::from(expanded)
}

/// The optional `#[config(crate = "path")]` override.
fn parse_crate_path(input: &DeriveInput) -> syn::Result<Option<syn::Path>> {
    let mut crate_path: Option<syn::Path> = None;
    for attr in input.attrs.iter().filter(|attr| attr.path().is_ident("config")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("crate") {
                let literal: LitStr = meta.value()?.parse()?;
                if literal.value().is_empty() {
                    return Err(syn::Error::new(
                        literal.span(),
                        "bee_config: #[config(crate = \"path\")] must not be empty",
                    ));
                }
                let path: syn::Path = literal.parse().map_err(|_| {
                    syn::Error::new(
                        literal.span(),
                        "bee_config: #[config(crate = \"path\")] is not a valid path",
                    )
                })?;
                if crate_path.replace(path).is_some() {
                    return Err(syn::Error::new(
                        literal.span(),
                        "bee_config: duplicate #[config(crate)] attribute",
                    ));
                }
                Ok(())
            } else {
                Err(meta.error("bee_config: unknown config attribute (expected crate)"))
            }
        })?;
    }
    Ok(crate_path)
}
