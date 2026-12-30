/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use proc_macro2::{Ident, TokenStream, TokenTree};
use quote::{format_ident, quote};
use syn::parse::ParseStream;
use syn::{Attribute, Data, DeriveInput, Fields, LitInt, Token, Type, parse_macro_input};

mod config_group;

#[proc_macro_attribute]
pub fn config_group(
    args: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    config_group::expand(args.into(), input.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[proc_macro_derive(Proto, attributes(proto))]
pub fn derive_proto(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

struct Removed {
    from: u16,
    until: u16,
    ty: Type,
}

impl Removed {
    fn present(&self) -> TokenStream {
        let Self { from, until, .. } = self;
        if *from == 0 {
            quote!(version < #until)
        } else {
            quote!((#from..#until).contains(&version))
        }
    }
}

#[derive(Default)]
struct Versions {
    since: u16,
    default: bool,
    oldest: Option<u16>,
    removed: Vec<Removed>,
    removed_at: Option<u16>,
    fallback: Option<Ident>,
}

fn versions(attrs: &[Attribute]) -> syn::Result<Versions> {
    let mut out = Versions::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("proto")) {
        attr.parse_args_with(|input: ParseStream| parse_versions(input, &mut out))?;
        if out.default && out.since == 0 {
            return Err(syn::Error::new_spanned(
                attr,
                "`default` needs the version that added the field",
            ));
        }
    }

    Ok(out)
}

fn parse_versions(input: ParseStream, out: &mut Versions) -> syn::Result<()> {
    while !input.is_empty() {
        if input.peek(LitInt) {
            out.since = input.parse::<LitInt>()?.base10_parse()?;
        } else {
            let word: Ident = input.parse()?;
            match word.to_string().as_str() {
                "default" => out.default = true,
                "fallback" => {
                    input.parse::<Token![=]>()?;
                    out.fallback = Some(input.parse()?);
                }
                "oldest" => {
                    input.parse::<Token![=]>()?;
                    out.oldest = Some(input.parse::<LitInt>()?.base10_parse()?);
                }
                "removed" => {
                    let content;
                    syn::parenthesized!(content in input);
                    let first = content.parse::<LitInt>()?.base10_parse()?;
                    if content.is_empty() {
                        out.removed_at = Some(first);
                    } else {
                        let (from, until) = if content.parse::<Option<Token![..]>>()?.is_some() {
                            (first, content.parse::<LitInt>()?.base10_parse()?)
                        } else {
                            (0, first)
                        };
                        content.parse::<Token![,]>()?;
                        let ty = content.parse()?;
                        out.removed.push(Removed { from, until, ty });
                    }
                }
                _ => {
                    return Err(syn::Error::new(
                        word.span(),
                        "expected a version, `default`, `oldest = N`, `fallback = Variant`, `removed(N)`, `removed(N, Type)` or `removed(M..N, Type)`",
                    ));
                }
            }
        }

        if !input.is_empty() {
            input.parse::<Token![,]>()?;
        }
    }

    Ok(())
}

struct Field {
    member: Option<Ident>,
    binding: Ident,
    ty: Type,
    since: u16,
    default: bool,
}

fn fields(fields: &Fields) -> syn::Result<Vec<Field>> {
    fields
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let v = versions(&f.attrs)?;
            if v.oldest.is_some() {
                return Err(syn::Error::new_spanned(f, "`oldest` belongs on the type"));
            }

            if v.fallback.is_some() {
                return Err(syn::Error::new_spanned(
                    f,
                    "`fallback` belongs on a variant",
                ));
            }

            if !v.removed.is_empty() || v.removed_at.is_some() {
                return Err(syn::Error::new_spanned(
                    f,
                    "`removed` belongs on the struct or variant that lost the field",
                ));
            }

            Ok(Field {
                member: f.ident.clone(),
                binding: format_ident!("__f{i}"),
                ty: f.ty.clone(),
                since: v.since,
                default: v.default,
            })
        })
        .collect()
}

fn codec() -> TokenStream {
    quote!(::gradient_wire::codec)
}

fn pattern(path: TokenStream, fields: &[Field], shape: &Fields) -> TokenStream {
    let bindings = fields.iter().map(|f| &f.binding);
    match shape {
        Fields::Named(_) => {
            let members = fields.iter().map(|f| &f.member);
            quote!(#path { #(#members: #bindings),* })
        }
        Fields::Unnamed(_) => quote!(#path ( #(#bindings),* )),
        Fields::Unit => path,
    }
}

fn fallback_value(fallback: &Ident, fields: &[Field], shape: &Fields) -> TokenStream {
    let values = fields.iter().map(|f| {
        let binding = &f.binding;
        quote!(::core::clone::Clone::clone(#binding))
    });
    match shape {
        Fields::Named(_) => {
            let members = fields.iter().map(|f| &f.member);
            quote!(Self::#fallback { #(#members: #values),* })
        }
        Fields::Unnamed(_) => quote!(Self::#fallback ( #(#values),* )),
        Fields::Unit => quote!(Self::#fallback),
    }
}

fn when_present(since: u16, body: TokenStream) -> TokenStream {
    if since > 0 {
        quote!(if version >= #since { #body })
    } else {
        quote!({ #body })
    }
}

fn field_versions(fields: &[Field], present_since: u16) -> (Vec<TokenStream>, Vec<TokenStream>) {
    let codec = codec();
    fields
        .iter()
        .map(|f| {
            let ty = &f.ty;
            let since = f.since.max(present_since);
            let oldest = if f.default {
                quote!(#codec::floor(<#ty as #codec::Proto>::OLDEST, #since))
            } else {
                let needed = f.since;
                quote!(#codec::floor(#codec::max(#needed, <#ty as #codec::Proto>::OLDEST), #present_since))
            };
            let newest = quote!(#codec::max(#since, <#ty as #codec::Proto>::NEWEST));
            (oldest, newest)
        })
        .unzip()
}

fn encode_removed(removed: &[Removed]) -> TokenStream {
    let codec = codec();
    let steps = removed.iter().map(|field @ Removed { ty, .. }| {
        let present = field.present();
        quote!(if #present { #codec::Proto::encode(&<#ty as ::core::default::Default>::default(), version, out)?; })
    });
    quote!(#(#steps)*)
}

fn decode_removed(removed: &[Removed]) -> TokenStream {
    let codec = codec();
    let steps = removed.iter().map(|field @ Removed { ty, .. }| {
        let present = field.present();
        quote!(if #present { <#ty as #codec::Proto>::decode(input, version)?; })
    });
    quote!(#(#steps)*)
}

fn encode_fields(fields: &[Field], present_since: u16) -> TokenStream {
    let codec = codec();
    let steps = fields.iter().map(|f| {
        let binding = &f.binding;
        let encode = quote!(#codec::Proto::encode(#binding, version, out)?;);
        if f.default {
            when_present(f.since.max(present_since), encode)
        } else {
            encode
        }
    });
    quote!(#(#steps)*)
}

fn sum_encoded_field_lengths(fields: &[Field], present_since: u16) -> TokenStream {
    let codec = codec();
    let steps = fields.iter().map(|f| {
        let binding = &f.binding;
        let add = quote!(size += #codec::Proto::encoded_size(#binding, version)?;);
        if f.default {
            when_present(f.since.max(present_since), add)
        } else {
            add
        }
    });
    quote!(#(#steps)*)
}

fn add_removed_default_len(removed: &[Removed]) -> TokenStream {
    let codec = codec();
    let steps = removed.iter().map(|field @ Removed { ty, .. }| {
        let present = field.present();
        quote!(if #present { size += #codec::Proto::encoded_size(&<#ty as ::core::default::Default>::default(), version)?; })
    });
    quote!(#(#steps)*)
}

fn decode_fields(fields: &[Field], present_since: u16) -> TokenStream {
    let codec = codec();
    let steps = fields.iter().map(|f| {
        let (binding, ty) = (&f.binding, &f.ty);
        let since = f.since.max(present_since);
        let decode = quote!(<#ty as #codec::Proto>::decode(input, version)?);
        if f.default {
            quote!(let #binding = if version >= #since { #decode } else { ::core::default::Default::default() };)
        } else {
            quote!(let #binding = #decode;)
        }
    });
    quote!(#(#steps)*)
}

fn describe_fields(fields: &[Field], removed: &[Removed], present_since: u16) -> TokenStream {
    if fields.is_empty() && removed.is_empty() {
        return quote!(out.push_str("{}"););
    }

    let codec = codec();
    let describe = |member: Option<&Ident>, ty: &Type| {
        let label = member.map(|name| {
            let label = format!("{name}:");
            quote!(out.push_str(#label);)
        });
        quote! {
            #codec::push_separator(out, &mut first);
            #label
            <#ty as #codec::Proto>::describe(version, out);
        }
    };
    let steps = fields.iter().map(|f| {
        when_present(
            f.since.max(present_since),
            describe(f.member.as_ref(), &f.ty),
        )
    });
    let removed_steps = removed.iter().map(|field @ Removed { ty, .. }| {
        let present = field.present();
        let step = describe(None, ty);
        quote!(if #present { #step })
    });
    quote!({
        out.push('{');
        let mut first = true;
        #(#steps)*
        #(#removed_steps)*
        out.push('}');
    })
}

struct Body {
    oldest: Vec<TokenStream>,
    newest: Vec<TokenStream>,
    encode: TokenStream,
    decode: TokenStream,
    describe: TokenStream,
    encoded_size: Option<TokenStream>,
}

fn struct_body(shape: &Fields, removed: &[Removed]) -> syn::Result<Body> {
    let fs = fields(shape)?;
    let (oldest, mut newest) = field_versions(&fs, 0);
    newest.extend(removed.iter().map(|r| r.until).map(|until| quote!(#until)));
    let pat = pattern(quote!(Self), &fs, shape);
    let encode = encode_fields(&fs, 0);
    let encode_removed = encode_removed(removed);
    let decode = decode_fields(&fs, 0);
    let decode_removed = decode_removed(removed);
    let bind = (!fs.is_empty()).then(|| quote!(let #pat = self;));
    let sum = sum_encoded_field_lengths(&fs, 0);
    let removed_len = add_removed_default_len(removed);
    Ok(Body {
        oldest,
        newest,
        encode: quote! { #bind #encode #encode_removed Ok(()) },
        decode: quote! { #decode #decode_removed Ok(#pat) },
        describe: describe_fields(&fs, removed, 0),
        encoded_size: Some(if fs.is_empty() && removed.is_empty() {
            quote!(Ok(0))
        } else {
            quote! { #bind let mut size = 0usize; #sum #removed_len Ok(size) }
        }),
    })
}

fn enum_body(name: &Ident, data: &syn::DataEnum) -> syn::Result<Body> {
    let codec = codec();
    let mut body = Body {
        oldest: Vec::new(),
        newest: Vec::new(),
        encode: TokenStream::new(),
        decode: TokenStream::new(),
        describe: TokenStream::new(),
        encoded_size: None,
    };
    let mut encode_arms = Vec::new();
    let mut decode_arms = Vec::new();
    let mut describe_arms = Vec::new();
    let mut previous = 0u16;
    let mut earlier: Vec<(Ident, u16)> = Vec::new();
    for (index, variant) in data.variants.iter().enumerate() {
        let v = versions(&variant.attrs)?;
        if v.default || v.oldest.is_some() {
            return Err(syn::Error::new_spanned(
                variant,
                "a variant takes only its version, `fallback = Variant`, `removed(N)` and `removed(N, Type)`",
            ));
        }

        if v.fallback.is_some() && v.since == 0 {
            return Err(syn::Error::new_spanned(
                variant,
                "`fallback` needs the version that added the variant",
            ));
        }

        if let Some(fallback) = &v.fallback
            && !earlier
                .iter()
                .any(|(name, since)| name == fallback && *since < v.since)
        {
            return Err(syn::Error::new_spanned(
                fallback,
                "`fallback` must name an earlier variant that older peers already know",
            ));
        }

        if v.since < previous {
            return Err(syn::Error::new_spanned(
                variant,
                "variants are append-only: a variant may not be older than the one before it",
            ));
        }

        previous = v.since;
        earlier.push((variant.ident.clone(), v.since));
        let since = v.since;
        let tag = index as u64;
        let ident = &variant.ident;
        let variant_label = ident.to_string();
        let shape_label = format!("{index}:{variant_label}");
        let fs = fields(&variant.fields)?;
        let (oldest, newest) = field_versions(&fs, since);
        body.oldest.extend(oldest);
        body.newest.extend(newest);
        body.newest.push(quote!(#since));
        body.newest.extend(
            v.removed
                .iter()
                .map(|r| r.until)
                .chain(v.removed_at)
                .map(|until| quote!(#until)),
        );
        let pat = pattern(quote!(Self::#ident), &fs, &variant.fields);
        let (encode, encode_removed) = (encode_fields(&fs, since), encode_removed(&v.removed));
        let (decode, decode_removed) = (decode_fields(&fs, since), decode_removed(&v.removed));
        let describe = describe_fields(&fs, &v.removed, since);
        let refuse_older_peer = match &v.fallback {
            Some(fallback) => {
                let older = fallback_value(fallback, &fs, &variant.fields);
                Some(quote! {
                    if version < #since {
                        return #codec::Proto::encode(&#older, version, out);
                    }
                })
            }
            None => (since > 0).then(|| {
                quote! {
                    if version < #since {
                        return Err(#codec::EncodeError::NewerThanPeer { variant: #variant_label, since: #since, version });
                    }
                }
            }),
        };
        let refuse_newer_peer = v.removed_at.map(|until| {
            quote! {
                if version >= #until {
                    return Err(#codec::EncodeError::RemovedForPeer { variant: #variant_label, until: #until, version });
                }
            }
        });
        let present = match (since > 0, v.removed_at) {
            (_, Some(until)) => quote!(if (#since..#until).contains(&version)),
            (true, None) => quote!(if version >= #since),
            (false, None) => TokenStream::new(),
        };
        encode_arms.push(quote! {
            #pat => { #refuse_older_peer #refuse_newer_peer #codec::put_varint(out, #tag); #encode #encode_removed }
        });
        decode_arms.push(quote! {
            #tag #present => { #decode #decode_removed Ok(#pat) }
        });
        describe_arms.push(quote! {
            #present {
                #codec::push_separator(out, &mut first);
                out.push_str(#shape_label);
                #describe
            }
        });
    }

    let ty = name.to_string();
    body.encode = quote! { match self { #(#encode_arms)* } Ok(()) };
    body.decode = quote! {
        match #codec::get_varint(input)? {
            #(#decode_arms)*
            tag => Err(#codec::DecodeError::UnknownVariant { ty: #ty, tag, version }),
        }
    };
    body.describe = quote! {
        out.push('[');
        let mut first = true;
        #(#describe_arms)*
        out.push(']');
    };
    Ok(body)
}

fn uses(body: &TokenStream, name: &str) -> bool {
    body.clone().into_iter().any(|tree| match tree {
        TokenTree::Ident(ident) => ident == name,
        TokenTree::Group(group) => uses(&group.stream(), name),
        _ => false,
    })
}

fn param(body: &TokenStream, name: &str) -> Ident {
    if uses(body, name) {
        format_ident!("{name}")
    } else {
        format_ident!("_{name}")
    }
}

fn expand(input: &DeriveInput) -> syn::Result<TokenStream> {
    let name = &input.ident;
    let top = versions(&input.attrs)?;
    let removed_on_enum = matches!(input.data, Data::Enum(_)) && !top.removed.is_empty();
    if top.since != 0
        || top.default
        || removed_on_enum
        || top.removed_at.is_some()
        || top.fallback.is_some()
    {
        return Err(syn::Error::new_spanned(
            name,
            "only `oldest = N` belongs on the type, plus `removed(N, Type)` on a struct",
        ));
    }

    let oldest_attr = top.oldest.unwrap_or(0);
    let codec = codec();
    let Body {
        oldest,
        newest,
        encode,
        decode,
        describe,
        encoded_size,
    } = match &input.data {
        Data::Struct(data) => struct_body(&data.fields, &top.removed)?,
        Data::Enum(data) => enum_body(name, data)?,
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(name, "unions are not supported"));
        }
    };

    let encode_version = param(&encode, "version");
    let encode_out = param(&encode, "out");
    let decode_input = param(&decode, "input");
    let decode_version = param(&decode, "version");
    let describe_version = param(&describe, "version");
    let describe_out = param(&describe, "out");
    let encoded_size = encoded_size.map(|body| {
        let version = param(&body, "version");
        quote! {
            fn encoded_size(&self, #version: u16) -> ::core::result::Result<usize, #codec::EncodeError> {
                #body
            }
        }
    });
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics #codec::Proto for #name #ty_generics #where_clause {
            const OLDEST: u16 = #codec::max_of(&[#oldest_attr #(, #oldest)*]);
            const NEWEST: u16 = #codec::max_of(&[#oldest_attr #(, #newest)*]);

            fn encode(&self, #encode_version: u16, #encode_out: &mut #codec::bytes::BytesMut) -> ::core::result::Result<(), #codec::EncodeError> {
                #encode
            }

            fn decode(#decode_input: &mut #codec::MessageInput, #decode_version: u16) -> ::core::result::Result<Self, #codec::DecodeError> {
                #decode
            }

            fn describe(#describe_version: u16, #describe_out: &mut ::std::string::String) {
                #describe
            }

            #encoded_size
        }
    })
}
