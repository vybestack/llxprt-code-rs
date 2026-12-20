use super::*;

/// Same-crate evidence: parsed source ASTs, unique top-level function locations, direct crate-root
/// exports, and identifiers that resolve to acknowledged crypto crates.
pub(super) struct CrateEvidence {
    pub(super) files: Vec<syn::File>,
    fns: HashMap<String, usize>,
    pub(super) fn_names: HashSet<String>,
    root_exports: HashSet<String>,
    pub(super) crypto: HashSet<String>,
    pub(super) local_methods: HashSet<String>,
}

impl CrateEvidence {
    /// Locate a uniquely named top-level `fn` item in its recorded source file.
    pub(super) fn fn_file(&self, name: &str) -> Option<&syn::File> {
        self.files.get(*self.fns.get(name)?)
    }

    pub(super) fn fn_item(&self, name: &str) -> Option<&syn::ItemFn> {
        let file = self.fn_file(name)?;
        for item in &file.items {
            if let syn::Item::Fn(f) = item {
                if f.sig.ident == name {
                    return Some(f);
                }
            }
        }
        None
    }

    /// Whether the crate root directly exports the named `fn`.
    pub(super) fn is_exported(&self, name: &str) -> bool {
        self.root_exports.contains(name)
    }
}

/// Parse every collected `src/**/*.rs` file. Conditional/item-generating syntax, duplicate
/// top-level function names, parse failures, and an absent library root all fail closed.
pub(super) fn build_crate_evidence(
    ws: &crate::tools::WorkspaceCap,
    roots: &HashSet<String>,
) -> Option<CrateEvidence> {
    let sources = collect_sources(ws)?;
    if !has_default_library_target(&sources)
        || !sources.iter().any(|s| s.rel == Path::new("src/lib.rs"))
    {
        return None;
    }
    let mut crypto = roots.clone();
    let mut local_methods = HashSet::new();
    let mut parsed_files = Vec::new();
    let mut lib_file = None;
    for src in sources
        .iter()
        .filter(|src| src.rel.extension().is_some_and(|ext| ext == "rs"))
    {
        let mut file: syn::File = syn::parse_str(&src.text).ok()?;
        // These inline modules are absent from the library linked by the external
        // consumer. Do not let their items supply evidence or reject production code.
        file.items.retain(|item| !inline_test_module(item));
        if flow::has_unsupported_item_syntax(&file) {
            return None;
        }
        collect_crypto_imports(&file, &mut crypto);
        if src.rel == Path::new("src/lib.rs") {
            lib_file = Some(parsed_files.len());
        }
        local_methods.extend(flow::local_method_names(&file));
        parsed_files.push(file);
    }
    finish_evidence(parsed_files, lib_file?, crypto, local_methods)
}

fn has_default_library_target(sources: &[SourceFile]) -> bool {
    let Some(manifest) = sources
        .iter()
        .find(|source| source.rel == Path::new("Cargo.toml"))
        .and_then(|source| source.text.parse::<toml::Value>().ok())
    else {
        return false;
    };
    if manifest
        .get("package")
        .and_then(|package| package.get("autolib"))
        .and_then(toml::Value::as_bool)
        == Some(false)
    {
        return false;
    }
    manifest
        .get("lib")
        .and_then(toml::Value::as_table)
        .and_then(|lib| lib.get("path"))
        .is_none_or(|path| path.as_str() == Some("src/lib.rs"))
}

fn collect_crypto_imports(file: &syn::File, crypto: &mut HashSet<String>) {
    for item in &file.items {
        if let syn::Item::Use(u) = item {
            let mut imported = HashSet::new();
            collect_use_tree(&u.tree, &mut Vec::new(), crypto, &mut imported);
            crypto.extend(imported);
        }
    }
}

fn finish_evidence(
    files: Vec<syn::File>,
    lib_file: usize,
    mut crypto: HashSet<String>,
    local_methods: HashSet<String>,
) -> Option<CrateEvidence> {
    let mut fns = HashMap::new();
    let mut root_exports = HashSet::new();
    let mut constructors = Vec::new();
    for (file_index, file) in files.iter().enumerate() {
        for item in &file.items {
            let syn::Item::Fn(function) = item else {
                continue;
            };
            let name = function.sig.ident.to_string();
            if fns.contains_key(&name) || fns.len() >= GRAPH_MAX_NODES {
                return None;
            }
            if file_index == lib_file && matches!(function.vis, syn::Visibility::Public(..)) {
                root_exports.insert(name.clone());
            }
            if returns_crypto_type(&function.sig.output, &crypto) {
                constructors.push(name.clone());
            }
            fns.insert(name, file_index);
        }
    }
    // A helper declared to return a crypto type can only hand back a value that crate built,
    // so calling it is the same evidence as calling the crate's constructor directly.
    crypto.extend(constructors);
    let fn_names = fns.keys().cloned().collect();
    Some(CrateEvidence {
        files,
        fns,
        fn_names,
        root_exports,
        crypto,
        local_methods,
    })
}

/// Whether a signature returns a type rooted in an imported crypto name, directly or as the
/// success value of `Result`/`Option`.
fn returns_crypto_type(output: &syn::ReturnType, crypto: &HashSet<String>) -> bool {
    let syn::ReturnType::Type(_, ty) = output else {
        return false;
    };
    let syn::Type::Path(ty) = &**ty else {
        return false;
    };
    if ty.qself.is_some() {
        return false;
    }
    let Some(root) = ty.path.segments.first() else {
        return false;
    };
    if crypto.contains(&root.ident.to_string()) {
        return true;
    }
    let [wrapper] = ty.path.segments.iter().collect::<Vec<_>>()[..] else {
        return false;
    };
    if wrapper.ident != "Result" && wrapper.ident != "Option" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &wrapper.arguments else {
        return false;
    };
    let Some(syn::GenericArgument::Type(syn::Type::Path(inner))) = args.args.first() else {
        return false;
    };
    inner.qself.is_none()
        && inner
            .path
            .segments
            .first()
            .is_some_and(|root| crypto.contains(&root.ident.to_string()))
}

fn inline_test_module(item: &syn::Item) -> bool {
    let syn::Item::Mod(module) = item else {
        return false;
    };
    module.content.is_some()
        && module.attrs.len() == 1
        && module.attrs[0].path().is_ident("cfg")
        && module.attrs[0]
            .parse_args::<syn::Ident>()
            .is_ok_and(|arg| arg == "test")
}
