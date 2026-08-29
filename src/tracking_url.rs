//! Synthesising public tracking URLs from a carrier and tracking
//! number.
//!
//! mailsift stamps a `trackingUrl` onto records it files, but only for
//! carriers it has a template for, and only since that feature landed
//! -- so most existing records have none. Rather than backfill the
//! files, we synthesise a URL at render time whenever we recognise the
//! carrier. A URL an extractor supplied always wins over this.
//!
//! The templates mirror mailsift's own `tracking_url_for`, so the two
//! agree on any carrier both know. These are the URLs the carriers
//! hand out on their public tracking pages; a format change on their
//! side is the failure mode.

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

/// Build a public tracking URL for a carrier and tracking number.
///
/// Returns `None` for carriers we have no template for, and for
/// tracking numbers that aren't ones a carrier would recognise.
pub fn tracking_url_for(carrier_id: &str, tracking_number: &str) -> Option<String> {
    let tracking = tracking_number.trim();
    if tracking.is_empty() {
        return None;
    }

    // Amazon order numbers are the dedup key for Amazon parcels, and
    // its tracker is per-marketplace.
    if let Some(domain) = amazon_domain(carrier_id) {
        let enc = encode(tracking);
        return Some(format!(
            "https://www.{domain}/progress-tracker/package/{enc}"
        ));
    }

    let enc = encode(tracking);
    let url = match carrier_id {
        "royal-mail" => {
            format!("https://www.royalmail.com/track-your-item#/tracking-results/{enc}")
        }
        "dpd" => format!("https://www.dpd.co.uk/service/tracking?parcel={enc}"),
        "postnl" => format!("https://jouw.postnl.nl/track-and-trace/{enc}-NL-NL"),
        "evri" | "hermes" => format!("https://www.evri.com/track/parcel/{enc}"),
        "parcelforce" => format!("https://www.parcelforce.com/track-trace?trackNumber={enc}"),
        "yodel" => format!("https://www.yodel.co.uk/tracking/{enc}"),
        "dhl" => format!("https://www.dhl.com/en/express/tracking.html?AWB={enc}"),
        "ups" => format!("https://www.ups.com/track?tracknum={enc}"),
        "fedex" => format!("https://www.fedex.com/fedextrack/?trknbr={enc}"),
        "usps" => format!("https://tools.usps.com/go/TrackConfirmAction?tLabels={enc}"),
        // bol.com keys its order pages on the order number, which
        // mailsift stores with a `bol-` prefix to keep it distinct
        // from other carriers' numbers.
        "bol" => {
            let order = tracking.strip_prefix("bol-").unwrap_or(tracking);
            if order.is_empty() {
                return None;
            }
            format!("https://www.bol.com/nl/nl/order-details/{}/", encode(order))
        }
        _ => return None,
    };
    Some(url)
}

/// Map an Amazon carrier id to its marketplace domain. mailsift's
/// extractors emit a per-marketplace id (`amazon-uk`, `amazon-de`,
/// ...); plain `amazon` is treated as the UK store, matching
/// mailsift's own template.
fn amazon_domain(carrier_id: &str) -> Option<&'static str> {
    match carrier_id {
        "amazon" | "amazon-uk" => Some("amazon.co.uk"),
        "amazon-de" => Some("amazon.de"),
        "amazon-nl" => Some("amazon.nl"),
        "amazon-es" => Some("amazon.es"),
        "amazon-fr" => Some("amazon.fr"),
        "amazon-it" => Some("amazon.it"),
        "amazon-us" => Some("amazon.com"),
        _ => None,
    }
}

fn encode(raw: &str) -> String {
    utf8_percent_encode(raw, NON_ALPHANUMERIC).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_carriers_get_a_url_containing_the_number() {
        for (carrier, number) in [
            ("royal-mail", "YT123278152GB"),
            ("dpd", "15976979782045"),
            ("postnl", "3SOPKZ664212625"),
            ("evri", "T03IZA0005407734"),
            ("parcelforce", "JD6120457"),
            ("yodel", "JD0002231362139224"),
            ("dhl", "00340434292135100186"),
            ("ups", "1ZW1677X6800407139"),
            ("fedex", "888919724694"),
            ("usps", "9400100000000000000000"),
        ] {
            let url =
                tracking_url_for(carrier, number).unwrap_or_else(|| panic!("no url for {carrier}"));
            assert!(url.contains(number), "{carrier}: {url}");
            assert!(url.starts_with("https://"), "{carrier}: {url}");
        }
    }

    #[test]
    fn matches_mailsift_templates() {
        // These must stay identical to mailsift's tracking_url_for, so
        // a record shows the same link whichever program wrote it.
        assert_eq!(
            tracking_url_for("royal-mail", "TQ123GB").unwrap(),
            "https://www.royalmail.com/track-your-item#/tracking-results/TQ123GB"
        );
        assert_eq!(
            tracking_url_for("dpd", "15500806388448").unwrap(),
            "https://www.dpd.co.uk/service/tracking?parcel=15500806388448"
        );
        assert_eq!(
            tracking_url_for("evri", "T03IZA0005407734").unwrap(),
            "https://www.evri.com/track/parcel/T03IZA0005407734"
        );
        assert_eq!(
            tracking_url_for("ups", "1ZW1677X6800407139").unwrap(),
            "https://www.ups.com/track?tracknum=1ZW1677X6800407139"
        );
    }

    #[test]
    fn hermes_is_evri() {
        assert_eq!(
            tracking_url_for("hermes", "T03IZA0005407734"),
            tracking_url_for("evri", "T03IZA0005407734")
        );
    }

    #[test]
    fn amazon_marketplaces_get_their_own_domain() {
        assert!(
            tracking_url_for("amazon-uk", "026-1728891-1719529")
                .unwrap()
                .starts_with("https://www.amazon.co.uk/progress-tracker/package/")
        );
        assert!(
            tracking_url_for("amazon-de", "303-1511725-5379520")
                .unwrap()
                .starts_with("https://www.amazon.de/")
        );
        assert!(
            tracking_url_for("amazon-nl", "403-9232924-2690708")
                .unwrap()
                .starts_with("https://www.amazon.nl/")
        );
        assert!(
            tracking_url_for("amazon-us", "103-8453756-1273017")
                .unwrap()
                .starts_with("https://www.amazon.com/")
        );
        // Bare `amazon` is the UK store, as in mailsift.
        assert!(
            tracking_url_for("amazon", "026-1728891-1719529")
                .unwrap()
                .starts_with("https://www.amazon.co.uk/")
        );
    }

    #[test]
    fn bol_strips_its_prefix() {
        let url = tracking_url_for("bol", "bol-C000C2C9RW").unwrap();
        assert_eq!(url, "https://www.bol.com/nl/nl/order-details/C000C2C9RW/");
        // A number without the prefix is used as-is.
        assert_eq!(
            tracking_url_for("bol", "C000C2C9RW").unwrap(),
            "https://www.bol.com/nl/nl/order-details/C000C2C9RW/"
        );
    }

    #[test]
    fn bol_prefix_alone_yields_nothing() {
        assert_eq!(tracking_url_for("bol", "bol-"), None);
    }

    #[test]
    fn unknown_carrier_yields_nothing() {
        assert_eq!(tracking_url_for("moon-post", "X123"), None);
        assert_eq!(tracking_url_for("", "X123"), None);
    }

    #[test]
    fn empty_tracking_number_yields_nothing() {
        assert_eq!(tracking_url_for("royal-mail", ""), None);
        assert_eq!(tracking_url_for("royal-mail", "   "), None);
        assert_eq!(tracking_url_for("amazon-uk", ""), None);
    }

    #[test]
    fn special_characters_are_percent_encoded() {
        let url = tracking_url_for("royal-mail", "AB 12/34").unwrap();
        assert!(url.contains("AB%2012%2F34"), "got: {url}");
        // A number that would otherwise inject a query parameter.
        let url = tracking_url_for("ups", "X&admin=1").unwrap();
        assert!(!url.contains("&admin=1"), "got: {url}");
    }
}
