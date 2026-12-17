use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::{ToTokens, quote};
use sha2::{Digest, Sha256};
use syn::spanned::Spanned;

pub(crate) struct Symbol {
    pub(crate) name: String,
    pub(crate) public: bool,
    pub(crate) display: String,
    pub(crate) lines: (usize, usize),
    pub(crate) overload: Option<[u8; 32]>,
    pub(crate) signature_hash: [u8; 32],
    pub(crate) full_hash: [u8; 32],
}

impl Symbol {
    pub(crate) fn outline(&self, ranges: bool) -> String {
        let (start, end) = self.lines;
        let mut line = if ranges && end > start {
            format!("L{start}-L{end}")
        } else {
            format!("L{start}")
        };
        line.push(' ');
        let mut chars = self.display.chars();
        line.extend(chars.by_ref().take(499));
        if let Some(last) = chars.next() {
            line.push(if chars.next().is_none() { last } else { '…' });
        }
        line
    }
}

pub(crate) fn hash(bytes: impl AsRef<[u8]>) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub(crate) fn supported(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some(
            "rs" | "ts"
                | "tsx"
                | "py"
                | "go"
                | "c"
                | "h"
                | "cc"
                | "cpp"
                | "cxx"
                | "hpp"
                | "hh"
                | "hxx"
        )
    )
}

pub(crate) fn extract(path: &Path, source: &str) -> Option<Vec<Symbol>> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("rs") => syn::parse_file(source)
            .map(|ast| rust_symbols(&ast.items))
            .ok(),
        Some("ts" | "tsx") => Some(crate::typescript::symbols(source)),
        Some("py") => Some(crate::symbols_multi::python_symbols(source)),
        Some("go") => Some(crate::symbols_multi::go_symbols(source)),
        Some("c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx") => {
            Some(crate::symbols_multi::cpp_symbols(source))
        }
        _ => Some(Vec::new()),
    }
}

pub(crate) fn changes(before: Vec<Symbol>, after: Vec<Symbol>) -> Vec<String> {
    let group = |symbols: Vec<Symbol>| {
        let mut result = BTreeMap::<String, Vec<Symbol>>::new();
        for symbol in symbols {
            result.entry(symbol.name.clone()).or_default().push(symbol);
        }
        result
    };
    let mut old = group(before);
    let mut new = group(after);
    let keys = old
        .keys()
        .chain(new.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut rows = Vec::new();
    for key in keys {
        let before = old.remove(&key).unwrap_or_default();
        let mut after = new.remove(&key).unwrap_or_default();
        let overloaded = before.len() > 1 || after.len() > 1;
        for previous in before {
            let partner = if overloaded && let Some(params) = previous.overload {
                after
                    .iter()
                    .position(|symbol| symbol.overload == Some(params))
            } else {
                (!after.is_empty()).then_some(0)
            };
            let Some(index) = partner else {
                rows.push(format!(
                    "{} {key}: {}",
                    if previous.public { "! -" } else { "-" },
                    previous.display
                ));
                continue;
            };
            let current = after.remove(index);
            if previous.signature_hash != current.signature_hash {
                let prefix = if previous.public || current.public {
                    "!"
                } else {
                    "~"
                };
                rows.push(format!("{prefix} {key}: {}", current.display));
            } else if previous.full_hash != current.full_hash {
                rows.push(format!("~ {key}: {}", current.display));
            }
        }
        rows.extend(
            after
                .into_iter()
                .map(|current| format!("+ {key}: {}", current.display)),
        );
    }
    rows
}

pub(crate) fn rust_symbols(items: &[syn::Item]) -> Vec<Symbol> {
    let mut symbols = Vec::new();
    rust_walk(items, "", &mut symbols);
    symbols
}

fn public(vis: &syn::Visibility) -> bool {
    matches!(vis, syn::Visibility::Public(_))
}

fn rust_symbol(
    name: String,
    public: bool,
    lines: (usize, usize),
    display: TokenStream,
    signature: TokenStream,
    full: &impl ToTokens,
) -> Symbol {
    Symbol {
        name,
        public,
        lines,
        display: display.to_string(),
        overload: None,
        signature_hash: hash(signature.to_string()),
        full_hash: hash(full.to_token_stream().to_string()),
    }
}

fn without_empty_body(tokens: TokenStream) -> TokenStream {
    let mut tokens = tokens.into_iter().collect::<Vec<_>>();
    if matches!(tokens.last(), Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Brace && group.stream().is_empty())
    {
        tokens.pop();
    }
    tokens.into_iter().collect()
}

fn rust_walk(items: &[syn::Item], prefix: &str, symbols: &mut Vec<Symbol>) {
    for item in items {
        let end = item.span().end().line;
        match item {
            syn::Item::Fn(item) => {
                let (vis, sig) = (&item.vis, &item.sig);
                let display = quote!(#vis #sig);
                symbols.push(rust_symbol(
                    format!("{prefix}{}", sig.ident),
                    public(vis),
                    (sig.fn_token.span.start().line, end),
                    display.clone(),
                    display,
                    item,
                ));
            }
            syn::Item::Mod(item) => {
                let (vis, ident) = (&item.vis, &item.ident);
                let display = quote!(#vis mod #ident);
                symbols.push(rust_symbol(
                    format!("{prefix}{ident}"),
                    public(vis),
                    (item.mod_token.span.start().line, end),
                    display.clone(),
                    display,
                    item,
                ));
                if let Some((_, items)) = &item.content {
                    rust_walk(items, &format!("{prefix}{ident}::"), symbols);
                }
            }
            syn::Item::Struct(item) => {
                let (vis, ident, generics) = (&item.vis, &item.ident, &item.generics);
                let clause = &generics.where_clause;
                let mut api = item.clone();
                api.attrs.clear();
                for field in api.fields.iter_mut() {
                    field.attrs.clear();
                    if !public(&field.vis) {
                        // Private field names and types are implementation details.
                        field.ident = field
                            .ident
                            .as_ref()
                            .map(|_| syn::Ident::new("private", proc_macro2::Span::call_site()));
                        field.ty = syn::parse_quote!(());
                    }
                }
                symbols.push(rust_symbol(
                    format!("{prefix}{ident}"),
                    public(vis),
                    (item.struct_token.span.start().line, end),
                    quote!(#vis struct #ident #generics #clause),
                    api.to_token_stream(),
                    item,
                ));
            }
            syn::Item::Enum(item) => {
                let (vis, ident, generics) = (&item.vis, &item.ident, &item.generics);
                let clause = &generics.where_clause;
                symbols.push(rust_symbol(
                    format!("{prefix}{ident}"),
                    public(vis),
                    (item.enum_token.span.start().line, end),
                    quote!(#vis enum #ident #generics #clause),
                    item.to_token_stream(),
                    item,
                ));
            }
            syn::Item::Trait(item) => {
                let owner = format!("{prefix}{}", item.ident);
                let exposed = public(&item.vis);
                let mut header = item.clone();
                header.attrs.clear();
                header.items.clear();
                let display = without_empty_body(header.to_token_stream());
                let mut api = item.clone();
                for member in &mut api.items {
                    if let syn::TraitItem::Fn(member) = member {
                        // Retain the presence of a default without hashing its body.
                        if member.default.is_some() {
                            member.default = Some(syn::parse_quote!({}));
                        }
                    }
                }
                symbols.push(rust_symbol(
                    owner.clone(),
                    exposed,
                    (item.trait_token.span.start().line, end),
                    display,
                    api.to_token_stream(),
                    item,
                ));
                for member in &item.items {
                    if let syn::TraitItem::Fn(member) = member {
                        let sig = &member.sig;
                        symbols.push(rust_symbol(
                            format!("{owner}::{}", sig.ident),
                            exposed,
                            (sig.fn_token.span.start().line, member.span().end().line),
                            sig.to_token_stream(),
                            sig.to_token_stream(),
                            member,
                        ));
                    }
                }
            }
            syn::Item::Impl(item) => {
                let ty = &item.self_ty;
                let owner = if let Some((tr, _)) = &item.trait_ {
                    format!(
                        "{prefix}impl {} for {}",
                        tr.to_token_stream(),
                        ty.to_token_stream()
                    )
                } else {
                    format!("{prefix}{}", ty.to_token_stream())
                };
                let mut header = item.clone();
                header.attrs.clear();
                header.items.clear();
                let display = without_empty_body(header.to_token_stream());
                symbols.push(rust_symbol(
                    format!("{owner} [impl]"),
                    false,
                    (item.impl_token.span.start().line, end),
                    display.clone(),
                    display,
                    item,
                ));
                for member in &item.items {
                    if let syn::ImplItem::Fn(member) = member {
                        let (vis, sig) = (&member.vis, &member.sig);
                        let display = quote!(#vis #sig);
                        symbols.push(rust_symbol(
                            format!("{owner}::{}", sig.ident),
                            public(vis),
                            (sig.fn_token.span.start().line, member.span().end().line),
                            display.clone(),
                            display,
                            member,
                        ));
                    }
                }
            }
            _ => {}
        }
    }
}
