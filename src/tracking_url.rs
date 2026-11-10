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

/// Carriers offered in the manual-add form, ordered alphabetically by
/// label.
///
/// `id` matches `provider.@id` in the parcel record; `label` is what
/// the dropdown shows.
pub const KNOWN_CARRIERS: &[(&str, &str)] = &[
    ("amazon-de", "Amazon DE"),
    ("amazon-es", "Amazon ES"),
    ("amazon-fr", "Amazon FR"),
    ("amazon-it", "Amazon IT"),
    ("amazon-nl", "Amazon NL"),
    ("amazon-uk", "Amazon UK"),
    ("amazon-us", "Amazon US"),
    ("bol", "bol.com"),
    ("dhl", "DHL"),
    ("dhl-paket", "DHL Paket"),
    ("dpd", "DPD"),
    ("evri", "Evri"),
    ("fedex", "FedEx"),
    ("gls", "GLS"),
    ("inpost", "InPost"),
    ("laposte", "La Poste"),
    ("parcelforce", "Parcelforce"),
    ("postnl", "PostNL"),
    ("postnord", "PostNord"),
    ("royal-mail", "Royal Mail"),
    ("ups", "UPS"),
    ("usps", "USPS"),
    ("yodel", "Yodel"),
];

/// The label for a carrier id, when it is one we know.
pub fn carrier_label(carrier_id: &str) -> Option<&'static str> {
    KNOWN_CARRIERS
        .iter()
        .find(|(id, _)| *id == carrier_id)
        .map(|(_, label)| *label)
}

/// Look up a known carrier by id or label, ignoring case, returning its
/// id.
pub fn find_carrier(name: &str) -> Option<&'static str> {
    KNOWN_CARRIERS
        .iter()
        .find(|(id, label)| id.eq_ignore_ascii_case(name) || label.eq_ignore_ascii_case(name))
        .map(|(id, _)| *id)
}

/// Build a public tracking URL for a carrier, tracking number, and
/// optional delivery postcode.
///
/// Returns `None` for carriers we have no template for, for empty
/// tracking numbers, and for templates that need a postcode when none
/// was given. Callers can check [`carrier_needs_postcode`] beforehand
/// if they want to prompt the user rather than just drop the link.
pub fn tracking_url_for(
    carrier_id: &str,
    tracking_number: &str,
    postcode: Option<&str>,
) -> Option<String> {
    let tracking = tracking_number.trim();
    if tracking.is_empty() {
        return None;
    }

    // Amazon order numbers are the dedup key for Amazon parcels, and
    // its tracker is per-marketplace. The order number goes in a
    // query parameter: the path-segment form mailsift uses lands on
    // the general orders page rather than the parcel.
    //
    // Amazon's own links also carry an `itemId` saying which shipment
    // of the order this is, which we don't have -- so a multi-parcel
    // order opens on whichever one Amazon picks.
    if let Some(domain) = amazon_domain(carrier_id) {
        let enc = encode(tracking);
        return Some(format!(
            "https://www.{domain}/progress-tracker/package/?orderId={enc}"
        ));
    }

    let enc = encode(tracking);
    let url = match carrier_id {
        "royal-mail" => {
            format!("https://www.royalmail.com/track-your-item#/tracking-results/{enc}")
        }
        "dpd" => format!("https://www.dpd.co.uk/service/tracking?parcel={enc}"),
        "gls" => {
            // GLS keys its public page on the 11-digit parcel number;
            // tracking mails sometimes quote 12 digits (with a check
            // digit) that the page would otherwise reject.
            let number = gls_tracking_number(tracking);
            if number.is_empty() {
                return None;
            }
            format!(
                "https://www.gls-pakete.de/sendungsverfolgung?match={}",
                encode(&number)
            )
        }
        "postnl" => {
            // PostNL's tracker keys on `<barcode>-<country>-<postcode>`
            // and shows a "packet not found" page without it. Better to
            // return no link and let the UI prompt for one than to send
            // the user to a dead page.
            let pc = normalise_postcode(postcode?);
            if pc.is_empty() {
                return None;
            }
            format!("https://jouw.postnl.nl/track-and-trace/{enc}-NL-{pc}")
        }
        "postnord" => format!("https://tracking.postnord.com/en/tracking?id={enc}"),
        "evri" | "hermes" => format!("https://www.evri.com/track/parcel/{enc}"),
        "parcelforce" => format!("https://www.parcelforce.com/track-trace?trackNumber={enc}"),
        "yodel" => format!("https://www.yodel.co.uk/tracking/{enc}"),
        "inpost" => format!("https://inpost.co.uk/tracking/result?parcel_code={enc}"),
        "dhl-paket" => dhl_paket_url(&enc),
        // Plain `dhl` is DHL Express unless the number is plainly a
        // German parcel, which the Express page would not find.
        "dhl" if is_dhl_paket_nve(tracking) => dhl_paket_url(&enc),
        "dhl" => format!("https://www.dhl.com/en/express/tracking.html?AWB={enc}"),
        "ups" => format!("https://www.ups.com/track?tracknum={enc}"),
        "fedex" => format!("https://www.fedex.com/fedextrack/?trknbr={enc}"),
        "usps" => format!("https://tools.usps.com/go/TrackConfirmAction?tLabels={enc}"),
        "laposte" | "colissimo" => {
            format!("https://www.laposte.fr/outils/suivre-vos-envois?code={enc}")
        }
        // bol.com puts order pages behind a login, and the per-order
        // path could not be confirmed from outside it -- every
        // candidate redirects to the login before any order lookup.
        // Link to the order list instead, which is verifiably real;
        // the order number is on the record for you to match up.
        // TODO: link straight to the order once the authenticated
        // path is known.
        "bol" => "https://www.bol.com/nl/nl/rnwy/account/bestellingen".to_string(),
        _ => return None,
    };
    Some(url)
}

/// Whether this carrier's public tracking URL needs a delivery
/// postcode. Callers can use this to prompt the user for one when the
/// parcel record has none, rather than silently dropping the link.
///
/// Mirrors the `Carrier::needs_postcode` split on the poller side.
pub fn carrier_needs_postcode(carrier_id: &str) -> bool {
    matches!(carrier_id, "postnl")
}

fn dhl_paket_url(enc: &str) -> String {
    format!("https://www.dhl.de/de/privatkunden/pakete-empfangen/verfolgen.html?piececode={enc}")
}

/// A DHL Paket NVE: an SSCC under Deutsche Post DHL's GS1 company
/// prefix 340434, written as 20 digits with the leading `00`
/// application identifier. DHL Express waybills are much shorter.
fn is_dhl_paket_nve(tracking: &str) -> bool {
    tracking.len() == 20
        && tracking.starts_with("00340434")
        && tracking.bytes().all(|b| b.is_ascii_digit())
}

/// GLS parcel number as the public page expects it: 11 ASCII digits.
/// A 12-digit form carries a check digit that the page rejects.
fn gls_tracking_number(raw: &str) -> String {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    if digits.len() == 12 {
        digits[..11].to_string()
    } else {
        digits
    }
}

/// Alphanumerics uppercased, spacing removed. Matches the shape the
/// PostNL and DPD endpoints expect.
fn normalise_postcode(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase()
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
    fn find_carrier_matches_id_or_label_ignoring_case() {
        assert_eq!(find_carrier("dpd"), Some("dpd"));
        assert_eq!(find_carrier("DPD"), Some("dpd"));
        assert_eq!(find_carrier("Royal-Mail"), Some("royal-mail"));
        assert_eq!(find_carrier("royal mail"), Some("royal-mail"));
        assert_eq!(find_carrier("BOL.COM"), Some("bol"));
    }

    #[test]
    fn find_carrier_rejects_unknown_names() {
        assert_eq!(find_carrier("pigeon"), None);
        assert_eq!(find_carrier(""), None);
    }

    #[test]
    fn known_carriers_get_a_url_containing_the_number() {
        for (carrier, number, postcode) in [
            ("royal-mail", "YT123278152GB", None),
            ("dpd", "15976979782045", None),
            ("gls", "12345678901", None),
            ("postnl", "3SOPKZ664212625", Some("3533TK")),
            ("postnord", "RR078278874SE", None),
            ("evri", "T03IZA0005407734", None),
            ("parcelforce", "JD6120457", None),
            ("yodel", "JD0002231362139224", None),
            ("inpost", "JJD0000000000000000007", None),
            ("dhl", "00340434292135100186", None),
            ("dhl-paket", "00340434292135100186", None),
            ("ups", "1ZW1677X6800407139", None),
            ("fedex", "888919724694", None),
            ("usps", "9400100000000000000000", None),
            ("laposte", "6A18987970674", None),
        ] {
            let url = tracking_url_for(carrier, number, postcode)
                .unwrap_or_else(|| panic!("no url for {carrier}"));
            assert!(url.contains(number), "{carrier}: {url}");
            assert!(url.starts_with("https://"), "{carrier}: {url}");
        }
    }

    #[test]
    fn matches_mailsift_templates() {
        // These must stay identical to mailsift's tracking_url_for, so
        // a record shows the same link whichever program wrote it.
        assert_eq!(
            tracking_url_for("royal-mail", "TQ123GB", None).unwrap(),
            "https://www.royalmail.com/track-your-item#/tracking-results/TQ123GB"
        );
        assert_eq!(
            tracking_url_for("dpd", "15500806388448", None).unwrap(),
            "https://www.dpd.co.uk/service/tracking?parcel=15500806388448"
        );
        assert_eq!(
            tracking_url_for("evri", "T03IZA0005407734", None).unwrap(),
            "https://www.evri.com/track/parcel/T03IZA0005407734"
        );
        assert_eq!(
            tracking_url_for("ups", "1ZW1677X6800407139", None).unwrap(),
            "https://www.ups.com/track?tracknum=1ZW1677X6800407139"
        );
    }

    #[test]
    fn inpost_links_to_the_result_page() {
        // The page the inpost.co.uk search form and the old Yodel
        // tracking URLs both land on.
        assert_eq!(
            tracking_url_for("inpost", "JJD0000000000000000007", None).unwrap(),
            "https://inpost.co.uk/tracking/result?parcel_code=JJD0000000000000000007"
        );
    }

    #[test]
    fn dhl_paket_links_to_the_german_tracker() {
        assert_eq!(
            tracking_url_for("dhl-paket", "JJD000390007751234567", None).unwrap(),
            "https://www.dhl.de/de/privatkunden/pakete-empfangen/verfolgen.html?piececode=JJD000390007751234567"
        );
    }

    #[test]
    fn plain_dhl_picks_the_tracker_by_number_format() {
        // An Express waybill stays on the Express page, matching mailsift.
        assert_eq!(
            tracking_url_for("dhl", "1234567890", None).unwrap(),
            "https://www.dhl.com/en/express/tracking.html?AWB=1234567890"
        );
        // A Paket NVE would not be found there.
        assert_eq!(
            tracking_url_for("dhl", "00340434292135100186", None).unwrap(),
            "https://www.dhl.de/de/privatkunden/pakete-empfangen/verfolgen.html?piececode=00340434292135100186"
        );
        // 20 digits under another company prefix is not DHL's NVE.
        assert_eq!(
            tracking_url_for("dhl", "00123456789012345678", None).unwrap(),
            "https://www.dhl.com/en/express/tracking.html?AWB=00123456789012345678"
        );
    }

    #[test]
    fn gls_uses_the_eleven_digit_parcel_number() {
        // A plain 11-digit number is used as-is.
        assert_eq!(
            tracking_url_for("gls", "12345678901", None).unwrap(),
            "https://www.gls-pakete.de/sendungsverfolgung?match=12345678901"
        );
        // A 12-digit form (parcel number plus check digit, as GLS
        // tracking mails quote) is trimmed back to 11 so the page
        // doesn't bounce the search.
        assert_eq!(
            tracking_url_for("gls", "123456789012", None).unwrap(),
            "https://www.gls-pakete.de/sendungsverfolgung?match=12345678901"
        );
    }

    #[test]
    fn postnl_embeds_the_normalised_postcode() {
        // The URL is `<barcode>-NL-<postcode>` uppercased and unspaced.
        assert_eq!(
            tracking_url_for("postnl", "3SCCVZ035489981", Some("3533 tk")).unwrap(),
            "https://jouw.postnl.nl/track-and-trace/3SCCVZ035489981-NL-3533TK"
        );
    }

    #[test]
    fn postnord_links_to_the_tracking_page() {
        // tracking.postnord.com/<lang>/?id= redirects here client-side.
        assert_eq!(
            tracking_url_for("postnord", "RR078278874SE", None).unwrap(),
            "https://tracking.postnord.com/en/tracking?id=RR078278874SE"
        );
    }

    #[test]
    fn postnl_without_a_postcode_returns_nothing() {
        // The tracker shows a not-found page without a postcode. The
        // detail view uses this signal to prompt for one.
        assert_eq!(tracking_url_for("postnl", "3SCCVZ035489981", None), None);
        assert_eq!(
            tracking_url_for("postnl", "3SCCVZ035489981", Some("")),
            None
        );
        // A postcode with no alphanumerics doesn't count either.
        assert_eq!(
            tracking_url_for("postnl", "3SCCVZ035489981", Some("   ")),
            None
        );
    }

    #[test]
    fn carrier_needs_postcode_matches_the_template() {
        assert!(carrier_needs_postcode("postnl"));
        assert!(!carrier_needs_postcode("dpd"));
        assert!(!carrier_needs_postcode("royal-mail"));
        assert!(!carrier_needs_postcode("amazon-uk"));
        assert!(!carrier_needs_postcode("moon-post"));
    }

    #[test]
    fn hermes_is_evri() {
        assert_eq!(
            tracking_url_for("hermes", "T03IZA0005407734", None),
            tracking_url_for("evri", "T03IZA0005407734", None)
        );
    }

    #[test]
    fn colissimo_is_laposte() {
        assert_eq!(
            tracking_url_for("colissimo", "6A18987970674", None).unwrap(),
            "https://www.laposte.fr/outils/suivre-vos-envois?code=6A18987970674"
        );
        assert_eq!(
            tracking_url_for("laposte", "6A18987970674", None),
            tracking_url_for("colissimo", "6A18987970674", None)
        );
    }

    #[test]
    fn amazon_puts_the_order_in_a_query_parameter() {
        // The path-segment form resolves to the general orders page.
        assert_eq!(
            tracking_url_for("amazon-uk", "026-1728891-1719529", None).unwrap(),
            "https://www.amazon.co.uk/progress-tracker/package/?orderId=026%2D1728891%2D1719529"
        );
    }

    #[test]
    fn amazon_marketplaces_get_their_own_domain() {
        assert!(
            tracking_url_for("amazon-uk", "026-1728891-1719529", None)
                .unwrap()
                .starts_with("https://www.amazon.co.uk/progress-tracker/package/")
        );
        assert!(
            tracking_url_for("amazon-de", "303-1511725-5379520", None)
                .unwrap()
                .starts_with("https://www.amazon.de/")
        );
        assert!(
            tracking_url_for("amazon-nl", "403-9232924-2690708", None)
                .unwrap()
                .starts_with("https://www.amazon.nl/")
        );
        assert!(
            tracking_url_for("amazon-us", "103-8453756-1273017", None)
                .unwrap()
                .starts_with("https://www.amazon.com/")
        );
        // Bare `amazon` is the UK store, as in mailsift.
        assert!(
            tracking_url_for("amazon", "026-1728891-1719529", None)
                .unwrap()
                .starts_with("https://www.amazon.co.uk/")
        );
    }

    #[test]
    fn bol_links_to_the_order_list() {
        // Per-order pages sit behind bol's login and 404 when guessed,
        // so this is deliberately the list page.
        assert_eq!(
            tracking_url_for("bol", "bol-C000C2C9RW", None).unwrap(),
            "https://www.bol.com/nl/nl/rnwy/account/bestellingen"
        );
    }

    #[test]
    fn unknown_carrier_yields_nothing() {
        assert_eq!(tracking_url_for("moon-post", "X123", None), None);
        assert_eq!(tracking_url_for("", "X123", None), None);
    }

    #[test]
    fn empty_tracking_number_yields_nothing() {
        assert_eq!(tracking_url_for("royal-mail", "", None), None);
        assert_eq!(tracking_url_for("royal-mail", "   ", None), None);
        assert_eq!(tracking_url_for("amazon-uk", "", None), None);
    }

    #[test]
    fn special_characters_are_percent_encoded() {
        let url = tracking_url_for("royal-mail", "AB 12/34", None).unwrap();
        assert!(url.contains("AB%2012%2F34"), "got: {url}");
        // A number that would otherwise inject a query parameter.
        let url = tracking_url_for("ups", "X&admin=1", None).unwrap();
        assert!(!url.contains("&admin=1"), "got: {url}");
    }
}
