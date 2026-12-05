//! Thinking declaration facts engine adapters share.
//!
//! Some engines read a request's effort through their own fixed table of names rather than passing
//! the template's value through. These helpers let such adapters say at catalog load which
//! declared template values they can't send.

use dotcore_proto::dotcore::catalog::v1::ThinkingEffort;

/// OpenAI's effort level names, weakest to strongest, which every effort-aware engine knows.
pub(crate) const WELL_KNOWN_EFFORTS: [&str; 7] =
    ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The well-known names and `off`: what engines that read effort through their own name table know.
pub(crate) const WELL_KNOWN_EFFORTS_AND_OFF: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "off",
];

/// Every template value an effort declaration names: its levels' values, then its off value.
pub(crate) fn declared_values(effort: &ThinkingEffort) -> impl Iterator<Item = &str> {
    effort
        .levels
        .iter()
        .map(|level| level.value.as_str())
        .chain(effort.off.as_deref())
}

/// The `values` outside `accepted`, in order.
pub(crate) fn values_outside<'a>(
    values: impl Iterator<Item = &'a str>,
    accepted: &[&str],
) -> Vec<&'a str> {
    values.filter(|value| !accepted.contains(value)).collect()
}
