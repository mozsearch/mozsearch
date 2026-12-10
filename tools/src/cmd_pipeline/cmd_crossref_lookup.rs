use async_trait::async_trait;
use clap::Args;
use ustr::{Ustr, ustr};

use super::interface::{
    PipelineCommand, PipelineValues, SymbolCrossrefInfo, SymbolCrossrefInfoList, SymbolMetaFlags,
    SymbolQuality, SymbolRelation, fallback_pretty,
};

use crate::abstract_server::{AbstractServer, ErrorDetails, ErrorLayer, Result, ServerError};

/// Return the crossref data for one or more symbols received via pipeline or as
/// explicit arguments.
#[derive(Debug, Args)]
pub struct CrossrefLookup {
    /// Explicit symbols to lookup.
    #[clap(value_parser)]
    symbols: Vec<String>,
    // TODO: It might make sense to provide a way to filter the looked up data
    // by kind, although that could of course be its own command too.
    /// If the looked up symbol turns out to be a class with methods, instead of
    /// adding the class to the set, add its methods.
    #[clap(long, action)]
    methods: bool,

    /// If the looked up symbol is a type which fields' types mention (ex:
    /// `nsTArray<RefPtr<Foo>>`'s mention nsTArray, RefPtr and Foo), instead
    /// of adding the type to the set, add those fields, with their
    /// definitions and declarations but not their uses (the query language's
    /// `field-type:`; see crossref's `field-type-uses`).
    #[clap(long, action)]
    field_types: bool,

    /// Like `field_types`, for the functions with a parameter whose type
    /// mentions the type (`param-type:`; crossref's `param-type-uses`),
    /// without their uses (calls).
    #[clap(long, action)]
    param_types: bool,

    /// Like `field_types`, for the namespace-scope variables whose types
    /// mention the type (`var-type:`; crossref's `var-type-uses`).
    #[clap(long, action)]
    var_types: bool,

    /// Like `field_types`, for the functions whose return types mention the
    /// type (`return-type:`; crossref's `return-type-uses`).
    #[clap(long, action)]
    return_types: bool,

    /// Discards symbols whose pretty identifier is not an exact match for the
    /// symbol's `from_ident`.  This allows us to discard symbols from
    /// search-identifiers which were not an absolute identifier match.
    #[clap(short, long, value_parser)]
    exact_match: bool,
}

#[derive(Debug)]
pub struct CrossrefLookupCommand {
    pub args: CrossrefLookup,
}

#[async_trait]
impl PipelineCommand for CrossrefLookupCommand {
    async fn execute(
        &self,
        server: &(dyn AbstractServer + Send + Sync),
        input: PipelineValues,
    ) -> Result<PipelineValues> {
        // Because this pipeline stage can receive symbols from unfiltered user
        // input and we have no reason to believe the `Ustr` interned symbol
        // table contains all potentially known strings, we must operate in
        // String space until we get values back from the crossref lookup!
        let symbol_list: Vec<(Ustr, SymbolQuality, Option<Ustr>)> = match input {
            PipelineValues::SymbolList(sl) => sl
                .symbols
                .into_iter()
                .map(|info| (info.symbol, info.quality, info.from_identifier))
                .collect(),
            // Right now we're assuming that we're the first command in the
            // pipeline so that we would have no inputs if someone wants to use
            // arguments...
            PipelineValues::Void => self
                .args
                .symbols
                .iter()
                .map(|sym| (ustr(sym), SymbolQuality::ExplicitSymbol, None))
                .collect(),
            _ => {
                return Err(ServerError::StickyProblem(ErrorDetails {
                    layer: ErrorLayer::ConfigLayer,
                    message: "crossref-lookup needs a Void or SymbolList".to_string(),
                }));
            }
        };

        let mut symbol_crossref_infos = vec![];
        let mut unknown_symbols = vec![];
        for (symbol, quality, from_ident) in symbol_list {
            let Some(info) = server.crossref_lookup(&symbol).await? else {
                unknown_symbols.push(symbol);
                continue;
            };

            let fallback = fallback_pretty(server, &symbol, &info).await?;
            let crossref_info = SymbolCrossrefInfo {
                // Now that we've validted that the symbol exists via crossref
                // lookup, we know it's safe to mint a Ustr for it if it doesn't
                // exist.  (Otherwise hostile/broken callers could explode our
                // interning table.)
                symbol: ustr(&symbol),
                crossref_info: info,
                relation: SymbolRelation::Queried,
                quality,
                overloads_hit: vec![],
                flags: SymbolMetaFlags::default(),
                fallback_pretty: fallback,
            };
            if let (true, Some(pretty)) = (self.args.exact_match, from_ident)
                && pretty.to_lowercase() != crossref_info.get_pretty().to_lowercase()
            {
                continue;
            }
            if self.args.field_types
                || self.args.param_types
                || self.args.var_types
                || self.args.return_types
            {
                let data = &crossref_info.crossref_info;
                let users = if self.args.field_types {
                    data.field_type_uses.clone()
                } else if self.args.param_types {
                    data.param_type_uses.clone()
                } else if self.args.var_types {
                    data.var_type_uses.clone()
                } else {
                    data.return_type_uses.clone()
                };
                for user_sym in users.unwrap_or_default() {
                    let Some(mut user_info) = server.crossref_lookup(&user_sym).await? else {
                        unknown_symbols.push(user_sym);
                        continue;
                    };
                    // (Their declarations are the results, not their uses.)
                    user_info.uses = None;
                    user_info.assignments = None;
                    user_info.doc_uses = None;
                    let fallback = fallback_pretty(server, &user_sym, &user_info).await?;
                    symbol_crossref_infos.push(SymbolCrossrefInfo {
                        symbol: user_sym,
                        crossref_info: user_info,
                        relation: SymbolRelation::Queried,
                        quality: crossref_info.quality.clone(),
                        overloads_hit: vec![],
                        flags: SymbolMetaFlags::default(),
                        fallback_pretty: fallback,
                    });
                }
                continue;
            }
            if self.args.methods
                && let Some(method_syms) = crossref_info.get_method_symbols()
            {
                for method_sym in method_syms {
                    let Some(method_info) = server.crossref_lookup(&method_sym).await? else {
                        unknown_symbols.push(symbol);
                        continue;
                    };
                    let fallback = fallback_pretty(server, &method_sym, &method_info).await?;
                    symbol_crossref_infos.push(SymbolCrossrefInfo {
                        symbol: method_sym,
                        crossref_info: method_info,
                        relation: SymbolRelation::Queried,
                        quality: crossref_info.quality.clone(),
                        overloads_hit: vec![],
                        flags: SymbolMetaFlags::default(),
                        fallback_pretty: fallback,
                    });
                }
                continue;
            }

            symbol_crossref_infos.push(crossref_info);
        }

        Ok(PipelineValues::SymbolCrossrefInfoList(
            SymbolCrossrefInfoList {
                symbol_crossref_infos,
                unknown_symbols,
            },
        ))
    }
}
