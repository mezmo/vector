//! Central location for all VRL functions used in Vector.
//!
//! This crate provides a single source of truth for the complete set of VRL functions
//! available throughout Vector, combining:
//! - Standard VRL library functions (`vrl::stdlib::all`)
//! - Vector-specific functions (`vector_vrl::secret_functions`)
//! - Enrichment table functions (`enrichment::vrl_functions`)
//! - DNS tap parsing functions (optional, with `dnstap` feature)

#![deny(warnings)]

use vrl::{compiler::Function, path::OwnedTargetPath};

pub mod get_secret;
pub mod remove_secret;
pub mod set_secret;
pub mod set_semantic_meaning;

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum MetadataKey {
    Legacy(String),
    Query(OwnedTargetPath),
}

pub const LEGACY_METADATA_KEYS: [&str; 2] = ["datadog_api_key", "splunk_hec_token"];

/// Returns Vector-specific secret functions.
pub fn secret_functions() -> Vec<Box<dyn Function>> {
    vec![
        Box::new(set_semantic_meaning::SetSemanticMeaning) as _,
        Box::new(get_secret::GetSecret) as _,
        Box::new(remove_secret::RemoveSecret) as _,
        Box::new(set_secret::SetSecret) as _,
    ]
}

/// VRL stdlib functions left out of [`all`]. They reach the network, or expose the
/// worker's environment, host, or local files.
pub const DISABLED_VRL_FUNCTIONS: &[&str] = &[
    "dns_lookup",
    "encode_proto",
    "get_env_var",
    "get_hostname",
    "http_request",
    "parse_proto",
    "reverse_dns",
    "validate_json_schema",
];

/// Returns all VRL functions available in Vector, without [`DISABLED_VRL_FUNCTIONS`].
///
/// Every VRL compile site builds its function set from this, so the disabled
/// functions stay out of all of them.
#[allow(clippy::disallowed_methods)]
pub fn all() -> Vec<Box<dyn Function>> {
    iter_all_without_vrl_stdlib()
        .chain(vrl::stdlib::all())
        .filter(|f| !DISABLED_VRL_FUNCTIONS.contains(&f.identifier()))
        .collect()
}

/// Returns all VRL functions available only in Vector.
pub fn all_without_vrl_stdlib() -> Vec<Box<dyn Function>> {
    let functions = iter_all_without_vrl_stdlib();
    functions.collect()
}

fn iter_all_without_vrl_stdlib() -> impl Iterator<Item = Box<dyn Function>> {
    let functions = secret_functions()
        .into_iter()
        .chain(enrichment::vrl_functions());

    #[cfg(feature = "dnstap")]
    let functions = functions.chain(dnstap_parser::vrl_functions());

    #[cfg(feature = "vrl-metrics")]
    let functions = functions.chain(vector_vrl_metrics::all());

    functions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::disallowed_methods)] // The names come from the vrl stdlib itself.
    fn all_leaves_out_disabled_functions() {
        let stdlib = vrl::stdlib::all();
        // A misspelled or renamed entry would silently disable nothing.
        for name in DISABLED_VRL_FUNCTIONS {
            assert!(
                stdlib.iter().any(|f| f.identifier() == *name),
                "{name} is not a vrl stdlib function"
            );
        }

        let functions = all();
        for name in DISABLED_VRL_FUNCTIONS {
            assert!(
                !functions.iter().any(|f| f.identifier() == *name),
                "{name} is in all()"
            );
        }
    }
}
