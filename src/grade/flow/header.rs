//! Fixed-size framing may precede ciphertext, but arbitrary payload slices may not.
use super::{Flow, HashMap, LocalKind};

const MAX_HEADER_BYTES: usize = 64;

pub(super) fn constants(file: Option<&syn::File>) -> HashMap<String, (String, usize)> {
    file.into_iter()
        .flat_map(|f| &f.items)
        .filter_map(|item| {
            let syn::Item::Const(item) = item else {
                return None;
            };
            if let Some(len) = byte_string(&item.ty, &item.expr) {
                return Some((item.ident.to_string(), (BYTES.to_string(), len)));
            }
            let syn::Type::Path(ty) = &*item.ty else {
                return None;
            };
            let name = ty.path.get_ident()?.to_string();
            Some((item.ident.to_string(), (name, literal(&item.expr)?)))
        })
        .collect()
}

/// Type tag for a `&[u8]`/`&[u8; N]` constant initialized from a byte-string literal.
const BYTES: &str = "&[u8]";

/// The length of a byte-string literal bound to a `&[u8]` or `&[u8; N]` constant, such as a
/// file magic. A compile-time literal cannot carry plaintext or key material, so it is framing.
fn byte_string(ty: &syn::Type, expr: &syn::Expr) -> Option<usize> {
    let syn::Type::Reference(reference) = ty else {
        return None;
    };
    let element = match &*reference.elem {
        syn::Type::Slice(slice) => &slice.elem,
        syn::Type::Array(array) => &array.elem,
        _ => return None,
    };
    let syn::Type::Path(element) = &**element else {
        return None;
    };
    if !element.path.is_ident("u8") {
        return None;
    }
    let syn::Expr::Lit(lit) = expr else {
        return None;
    };
    let syn::Lit::ByteStr(bytes) = &lit.lit else {
        return None;
    };
    Some(bytes.value().len())
}

fn literal(expr: &syn::Expr) -> Option<usize> {
    let syn::Expr::Lit(lit) = expr else {
        return None;
    };
    let syn::Lit::Int(n) = &lit.lit else {
        return None;
    };
    n.base10_parse().ok()
}

fn constant<'a>(
    path: &syn::ExprPath,
    locals: &HashMap<String, LocalKind>,
    constants: &'a HashMap<String, (String, usize)>,
) -> Option<&'a (String, usize)> {
    let name = path.path.get_ident()?.to_string();
    if path.qself.is_some() || locals.contains_key(&name) {
        return None;
    }
    constants.get(&name)
}

pub(super) fn scalar(
    path: &syn::ExprPath,
    locals: &HashMap<String, LocalKind>,
    constants: &HashMap<String, (String, usize)>,
) -> Flow {
    match constant(path, locals, constants) {
        Some((ty, _)) if ty == "u8" => Flow::Header(1),
        Some((ty, len)) if ty == BYTES && *len <= MAX_HEADER_BYTES => Flow::Header(*len),
        _ => Flow::Untainted,
    }
}

pub(super) fn byte_array(
    repeat: &syn::ExprRepeat,
    locals: &HashMap<String, LocalKind>,
    constants: &HashMap<String, (String, usize)>,
) -> Option<usize> {
    let syn::Expr::Lit(lit) = &*repeat.expr else {
        return None;
    };
    let syn::Lit::Int(byte) = &lit.lit else {
        return None;
    };
    if byte.suffix() != "u8" {
        return None;
    }
    let len = match &*repeat.len {
        syn::Expr::Path(path) => {
            let (ty, n) = constant(path, locals, constants)?;
            if ty != "usize" {
                return None;
            }
            *n
        }
        expr => literal(expr)?,
    };
    (len <= MAX_HEADER_BYTES).then_some(len)
}

pub(super) fn combine_injected_flow(receiver: Flow, injected: Flow, method: &str) -> Flow {
    match (receiver, injected) {
        (Flow::Prefix(_), Flow::Tainted) if matches!(method, "extend_from_slice" | "append") => {
            Flow::Tainted
        }
        (prefix @ (Flow::Empty | Flow::Prefix(_)), Flow::Header(bytes))
            if method == "extend_from_slice" || (method == "push" && bytes == 1) =>
        {
            let used = match prefix {
                Flow::Prefix(n) => n,
                _ => 0,
            };
            if used + bytes <= MAX_HEADER_BYTES {
                Flow::Prefix(used + bytes)
            } else {
                Flow::Untainted
            }
        }
        (Flow::Empty, Flow::Crypto) | (Flow::Crypto, Flow::Crypto) => Flow::Crypto,
        (Flow::Empty, Flow::Tainted)
        | (Flow::Crypto, Flow::Tainted)
        | (Flow::Tainted, Flow::Crypto)
        | (Flow::Tainted, Flow::Tainted) => Flow::Tainted,
        _ => Flow::Untainted,
    }
}
