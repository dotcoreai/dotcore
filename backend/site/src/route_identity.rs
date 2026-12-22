//! Inference route identities, numbered `route-1`, `route-2` and so on.
//!
//! The site keeps the next number, which only moves forward, so a deleted route's identity is
//! never given to another route. Site files that lack that number, or declare routes beyond it,
//! stay valid: numbering then continues past the highest declared route.

use dotcore_proto::dotcore::{
    inference::v1::InferenceRoute,
    site::v1::{RouteIdentityAllocator, Site},
};

const PREFIX: &str = "route-";

/// Takes the next route identity from `allocator`, or `None` once every number is used.
pub(crate) fn allocate(
    allocator: &mut Option<RouteIdentityAllocator>,
    routes: &[InferenceRoute],
) -> Option<String> {
    let sequence = next_sequence(allocator.as_ref(), routes);
    // The last number is never issued, since nothing could record that it was used.
    let next_sequence = sequence.checked_add(1)?;
    *allocator = Some(RouteIdentityAllocator { next_sequence });
    Some(format!("{PREFIX}{sequence}"))
}

/// Moves the site's allocator past every numbered route it declares, so the numbers stay used
/// after those routes are removed. A site whose allocator is already past them is unchanged.
pub(crate) fn cover_declared_routes(site: &mut Site) {
    let next_sequence = next_sequence(
        site.route_identity_allocator.as_ref(),
        &site.inference_routes,
    );
    if next_sequence > stored_sequence(site.route_identity_allocator.as_ref()) {
        site.route_identity_allocator = Some(RouteIdentityAllocator { next_sequence });
    }
}

fn next_sequence(allocator: Option<&RouteIdentityAllocator>, routes: &[InferenceRoute]) -> u64 {
    let highest_declared = routes
        .iter()
        .filter_map(|route| {
            route
                .inference_route_id
                .strip_prefix(PREFIX)?
                .parse::<u64>()
                .ok()
        })
        .max()
        .unwrap_or(0);
    stored_sequence(allocator).max(highest_declared.saturating_add(1))
}

fn stored_sequence(allocator: Option<&RouteIdentityAllocator>) -> u64 {
    allocator.map_or(1, |allocator| allocator.next_sequence)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbering_continues_past_both_the_stored_number_and_the_highest_declared_route() {
        for (stored, declared, expected) in [
            (None, &[][..], "route-1"),
            (Some(0), &[], "route-1"),
            (Some(4), &[], "route-4"),
            (Some(4), &["route-2"], "route-4"),
            (Some(4), &["route-9", "route-2"], "route-10"),
            (None, &["route-3", "chat", "route-code"], "route-4"),
            // A number too large to ever be issued.
            (None, &["route-18446744073709551616"], "route-1"),
        ] {
            let mut allocator =
                stored.map(|next_sequence| RouteIdentityAllocator { next_sequence });

            let first = allocate(&mut allocator, &routes(declared)).expect("route identity");
            let second = allocate(&mut allocator, &[]).expect("next route identity");

            assert_eq!(first, expected, "stored {stored:?}, declared {declared:?}");
            assert_ne!(second, first);
        }
    }

    #[test]
    fn exhausted_numbers_allocate_nothing_rather_than_repeat() {
        let mut allocator = Some(RouteIdentityAllocator {
            next_sequence: u64::MAX - 1,
        });

        assert_eq!(
            allocate(&mut allocator, &[]).as_deref(),
            Some("route-18446744073709551614")
        );
        assert_eq!(allocate(&mut allocator, &[]), None);
        assert_eq!(
            allocate(&mut None, &routes(&["route-18446744073709551615"])),
            None
        );
    }

    #[test]
    fn declared_routes_raise_the_allocator_only_when_it_is_behind_them() {
        for (stored, declared, expected) in [
            (None, &["chat"][..], None),
            (None, &["route-7"], Some(8)),
            (Some(3), &["route-7"], Some(8)),
            (Some(9), &["route-7"], Some(9)),
        ] {
            let mut site = Site {
                inference_routes: routes(declared),
                route_identity_allocator: stored
                    .map(|next_sequence| RouteIdentityAllocator { next_sequence }),
                ..Default::default()
            };

            cover_declared_routes(&mut site);

            assert_eq!(
                site.route_identity_allocator
                    .map(|allocator| allocator.next_sequence),
                expected,
                "stored {stored:?}, declared {declared:?}"
            );
        }
    }

    fn routes(ids: &[&str]) -> Vec<InferenceRoute> {
        ids.iter()
            .map(|id| InferenceRoute {
                inference_route_id: (*id).to_owned(),
                ..Default::default()
            })
            .collect()
    }
}
