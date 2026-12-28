extern crate quote;
extern crate syn;
extern crate synstructure;

use quote::quote;
use syn::{
    Ident,
    parse::{Parse, ParseStream},
};
use synstructure::{AddBounds, BindStyle, Structure, decl_derive};

decl_derive! {
    [Trace, attributes(oscars_gc, unsafe_ignore_trace)] =>
    /// Derive the `Trace` trait.
    derive_trace
}

/// Derives the `Trace` trait.
#[allow(clippy::too_many_lines)]
fn derive_trace(mut s: Structure<'_>) -> proc_macro2::TokenStream {
    struct EmptyTrace {
        copy: bool,
        drop: bool,
    }

    impl Parse for EmptyTrace {
        fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
            let i: Ident = input.parse()?;

            if i != "empty_trace" && i != "unsafe_empty_trace" && i != "unsafe_no_drop" {
                let msg = format!(
                    "expected token \"empty_trace\", \"unsafe_empty_trace\" or \"unsafe_no_drop\", found {i:?}"
                );
                return Err(syn::Error::new_spanned(i.clone(), msg));
            }

            Ok(Self {
                copy: i == "empty_trace",
                drop: i == "empty_trace" || i != "unsafe_no_drop",
            })
        }
    }

    let mut drop = true;

    for attr in &s.ast().attrs {
        if attr.path().is_ident("oscars") {
            let trace = match attr.parse_args::<EmptyTrace>() {
                Ok(t) => t,
                Err(e) => return e.into_compile_error(),
            };

            if trace.copy {
                s.add_where_predicate(syn::parse_quote!(Self: Copy));
            }

            if !trace.drop {
                drop = false;
                continue;
            }

            return s.unsafe_bound_impl(
                quote!(::oscars::mark_sweep::Trace),
                quote! {
                    #[inline(always)]
                    unsafe fn trace(&self, _color: ::oscars::mark_sweep::TraceColor) {}
                    #[inline]
                    fn run_finalizer(&self) {
                        ::oscars::mark_sweep::Finalize::finalize(self)
                    }
                },
            );
        }
    }

    s.filter(|bi| {
        !bi.ast()
            .attrs
            .iter()
            .any(|attr| attr.path().is_ident("unsafe_ignore_trace"))
    });
    let trace_body = s.each(|bi| quote!(::oscars::mark_sweep::Trace::trace(#bi, color)));
    let trace_other_body = s.each(|bi| quote!(mark(#bi)));

    s.add_bounds(AddBounds::Fields);
    let trace_impl = s.unsafe_bound_impl(
        quote!(::oscars::mark_sweep::Trace),
        quote! {
            #[inline]
            unsafe fn trace(&self, color: ::oscars::mark_sweep::TraceColor) {
                #[allow(dead_code)]
                fn mark<T: ::oscars::mark_sweep::Trace + ?Sized>(it: &T, color: oscars::mark_sweep::TraceColor) {
                    unsafe {
                        ::oscars::mark_sweep::Trace::trace(it, color);
                    }
                }
                match *self { #trace_body }
            }
            #[inline]
            fn run_finalizer(&self) {
                ::oscars::mark_sweep::Finalize::finalize(self);
                #[allow(dead_code)]
                fn mark<T: ::oscars::mark_sweep::Trace + ?Sized>(it: &T) {
                    unsafe {
                        ::oscars::mark_sweep::Trace::run_finalizer(it);
                    }
                }
                match *self { #trace_other_body }
            }
        },
    );

    // We also implement drop to prevent unsafe drop implementations on this
    // type and encourage people to use Finalize. This implementation will
    // call `Finalize::finalize` if it is safe to do so.
    let drop_impl = if drop {
        s.unbound_impl(
            quote!(::core::ops::Drop),
            quote! {
                #[allow(clippy::inline_always)]
                #[inline(always)]
                fn drop(&mut self) {
                    ::oscars::mark_sweep::Finalize::finalize(self);
                }
            },
        )
    } else {
        quote!()
    };

    quote! {
        #trace_impl
        #drop_impl
    }
}

decl_derive! {
    [Finalize] =>
    /// Derive the `Finalize` trait: no finalizer, so `custom()` is `false`.
    ///
    /// Every collector shares `collectors::common::Finalize`, so one derive
    /// serves `mark_sweep` and `windowed`.
    derive_finalize
}

/// Derives the `Finalize` trait.
#[allow(clippy::needless_pass_by_value)]
fn derive_finalize(s: Structure<'_>) -> proc_macro2::TokenStream {
    s.unbound_impl(
        quote!(::oscars::collectors::common::Finalize),
        quote!(
            fn custom() -> bool {
                false
            }
        ),
    )
}

decl_derive! {
    [RelocatingTrace, attributes(unsafe_ignore_trace)] =>
    /// Derive `Trace` for the window-scoped `windowed` collector, which uses
    /// `collectors::traced::Trace`.
    ///
    /// A separate macro rather than a feature switch on [`Trace`]: the
    /// `mark_sweep` `Trace` has a different signature, and a feature would
    /// break every `mark_sweep` user in any build that enabled it.
    /// Re-exported as `oscars::windowed::Trace`,
    /// so call sites write `#[derive(Trace)]`.
    ///
    /// Fields marked `#[unsafe_ignore_trace]` are skipped.
    ///
    /// The type must not implement `Drop`, and the derive makes that a
    /// compile error: a collection drops a dead batch in no set order, so a
    /// destructor could read an object that was already dropped. Cleanup
    /// goes in `Finalize`, which runs while the whole batch is intact.
    derive_relocating_trace
}

/// Derives `collectors::traced::Trace`, relocation included: every field is
/// traced with `trace_child` and relocated with `relocate_child`, so a field
/// type that cannot relocate its own edges gets them pinned.
fn derive_relocating_trace(mut s: Structure<'_>) -> proc_macro2::TokenStream {
    let drop_guard = drop_guard(&s);
    s.filter(|bi| {
        !bi.ast()
            .attrs
            .iter()
            .any(|attr| attr.path().is_ident("unsafe_ignore_trace"))
    });
    let needs_finalize = needs_finalize_fn(
        &mut s,
        &quote!(::oscars::collectors::traced::Trace),
        &quote!(::oscars::collectors::traced::Finalize),
    );
    let trace_body =
        s.each(|bi| quote!(::oscars::collectors::traced::Tracer::trace_child(tracer, #bi)));
    let finalize_body =
        s.each(|bi| quote!(::oscars::collectors::traced::Trace::run_finalizer(#bi)));
    let mut by_mut = s.clone();
    by_mut.bind_with(|_| BindStyle::RefMut);
    let relocate_body = by_mut
        .each(|bi| quote!(::oscars::collectors::traced::Relocator::relocate_child(relocator, #bi)));
    s.add_bounds(AddBounds::Fields);
    let trace_impl = s.unsafe_bound_impl(
        quote!(::oscars::collectors::traced::Trace),
        quote! {
            #[inline]
            #[allow(unused_variables)]
            fn trace(&self, tracer: &mut ::oscars::collectors::traced::Tracer<'_>) {
                match *self { #trace_body }
            }

            #[inline]
            fn is_relocatable(&self) -> bool {
                true
            }

            #[inline]
            #[allow(unused_variables)]
            fn relocate(&mut self, relocator: &mut ::oscars::collectors::traced::Relocator<'_>) {
                match *self { #relocate_body }
            }

            #[inline]
            fn run_finalizer(&self) {
                ::oscars::collectors::traced::Finalize::finalize(self);
                ::oscars::collectors::traced::Trace::finalize_fields(self);
            }

            #[inline]
            fn finalize_fields(&self) {
                match *self { #finalize_body }
            }

            #needs_finalize
        },
    );
    quote! {
        #trace_impl
        #drop_guard
    }
}

/// Makes a `Drop` impl on the deriving type a compile error: the type gets
/// a marker trait that every `Drop` type also gets, so a `Drop` impl makes
/// the two overlap. Unlike an empty `impl Drop`, it adds no drop glue, so
/// `needs_drop` and the collectors' drop bookkeeping stay as the fields
/// make them.
fn drop_guard(s: &Structure<'_>) -> proc_macro2::TokenStream {
    let ast = s.ast();
    let name = &ast.ident;
    let (impl_generics, ty_generics, where_clause) = ast.generics.split_for_impl();
    quote! {
        const _: () = {
            trait DerivedTraceMustNotImplDropUseFinalize {}
            #[allow(drop_bounds)]
            impl<T: ::core::ops::Drop + ?::core::marker::Sized> DerivedTraceMustNotImplDropUseFinalize
                for T
            {
            }
            impl #impl_generics DerivedTraceMustNotImplDropUseFinalize
                for #name #ty_generics #where_clause
            {
            }
        };
    }
}

/// The derived `Trace::needs_finalize`: `Finalize::custom` of the type, or
/// any traced field's `needs_finalize`. Call after filtering out ignored
/// fields: their finalizers do not run either.
///
/// `needs_finalize` can only ask a sized field type, so a field whose type
/// mentions a `?Sized` type parameter also gets a `FieldTy: Sized` bound on
/// the impl: the derive then covers every sized instantiation, which is all
/// a collector allocates.
fn needs_finalize_fn(
    s: &mut Structure<'_>,
    trace: &proc_macro2::TokenStream,
    finalize: &proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
    let maybe_sized = maybe_sized_params(&s.ast().generics);
    let mut field_tys: Vec<&syn::Type> = Vec::new();
    let mut sized_bounds: Vec<syn::WherePredicate> = Vec::new();
    for bi in s.variants().iter().flat_map(|v| v.bindings()) {
        let ty = &bi.ast().ty;
        if field_tys.contains(&ty) {
            continue;
        }
        field_tys.push(ty);
        if bi
            .referenced_ty_params()
            .iter()
            .any(|p| maybe_sized.contains(p))
        {
            sized_bounds.push(syn::parse_quote!(#ty: ::core::marker::Sized));
        }
    }
    let fields = field_tys
        .iter()
        .map(|ty| quote!(|| <#ty as #trace>::needs_finalize()));
    let body = quote! {
        #[inline]
        fn needs_finalize() -> bool
        where
            Self: ::core::marker::Sized,
        {
            <Self as #finalize>::custom() #(#fields)*
        }
    };
    for bound in sized_bounds {
        s.add_where_predicate(bound);
    }
    body
}

/// Type parameters declared `?Sized`, inline or in the where clause.
fn maybe_sized_params(generics: &syn::Generics) -> Vec<Ident> {
    fn is_maybe(bound: &syn::TypeParamBound) -> bool {
        matches!(
            bound,
            syn::TypeParamBound::Trait(t) if matches!(t.modifier, syn::TraitBoundModifier::Maybe(_))
        )
    }
    let inline = generics
        .type_params()
        .filter(|p| p.bounds.iter().any(is_maybe))
        .map(|p| p.ident.clone());
    let in_where = generics
        .where_clause
        .iter()
        .flat_map(|w| &w.predicates)
        .filter_map(|pred| match pred {
            syn::WherePredicate::Type(t) if t.bounds.iter().any(is_maybe) => match &t.bounded_ty {
                syn::Type::Path(p) => p.path.get_ident().cloned(),
                _ => None,
            },
            _ => None,
        });
    inline.chain(in_where).collect()
}
