//! Pages that change without a page load, for the time without a network
//! (`OFFLINE=1`).
//!
//! The Kindle's browser asks the system for a connection at every page load
//! while there is none, also for a page of ours that needs no network. In
//! airplane mode that lays the system's question over the page, and with Wi-Fi
//! on but not connected it shows a spinner and then the list of networks. It
//! does not ask when a script fetches the next page and writes it into the
//! window. So without a network, and only then, every page carries the one
//! fixed script of swap.js, which does that for links, forms and the refresh of
//! a page that waits.
//!
//! Three headers go between the script and home.rs:
//!   * `X-Folio-Swap: 1` on every request of the script. A page of another
//!     origin cannot send it without asking first (a preflight), and that is a
//!     request we refuse. It opens nothing: host, token and origin are checked
//!     as for any other request;
//!   * `X-Folio-Offline: 1` on every page with the script. A page without it
//!     means that the network is back, and the script loads it for real;
//!   * `X-Folio-To` in place of `Location`: the browser follows a redirect by
//!     itself and keeps the script from seeing where it led.
//!
//! A page that is written into the window keeps the policy of the page before
//! it. So all of them have the same one ([`policy`]), whatever policy they have
//! with a network. It allows this script by the hash of its text and no other.
//!
//! See the panic-freedom note in home_http.rs.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::arithmetic_side_effects,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented
    )
)]

use std::sync::LazyLock;

use sha2::{Digest, Sha256};

use crate::home_http::{Request, Response};

const SCRIPT: &str = include_str!("swap.js");

/// How a page of ours says that it looks again by itself: the seconds, then
/// maybe `;url=` and where.
const REFRESH: &str = "<meta http-equiv='refresh' content='";

/// Does the request come from the script? Any other one is a page load.
pub fn by_script(request: &Request) -> bool {
    request.header("x-folio-swap") == Some("1")
}

/// The policy of every page with the script. Pictures are ours or, in a kept
/// document, in the page's own text.
pub fn policy() -> &'static str {
    static POLICY: LazyLock<String> = LazyLock::new(|| {
        format!(
            "default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'; \
             form-action 'self'; base-uri 'none'; frame-ancestors 'none'; \
             connect-src 'self'; script-src 'sha256-{}'",
            base64(&Sha256::digest(SCRIPT))
        )
    });
    &POLICY
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for three in bytes.chunks(3) {
        let bits = (0..3).fold(0u32, |bits, at| {
            bits.wrapping_shl(8) | three.get(at).copied().map_or(0, u32::from)
        });
        for (at, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            let digit = usize::try_from(bits.wrapping_shr(shift) & 63).unwrap_or(0);
            out.push(if at > three.len() {
                '='
            } else {
                DIGITS.get(digit).copied().map_or('=', char::from)
            });
        }
    }
    out
}

/// A page as it is sent without a network.
pub fn page(mut page: Response) -> Response {
    hand_over_refresh(&mut page.body);
    let end = b"</body>";
    let at = page
        .body
        .windows(end.len())
        .rposition(|part| part == end)
        .unwrap_or(page.body.len());
    let script = format!("<script>{SCRIPT}</script>\n").into_bytes();
    page.body.splice(at..at, script);
    Response {
        csp: Some(policy().to_string()),
        frame_src: None,
        offline: true,
        ..page
    }
}

/// A refresh the browser did by itself would be a page load. The script does it
/// instead: it finds the seconds and the address under another name.
fn hand_over_refresh(page: &mut Vec<u8>) {
    let refresh = REFRESH.as_bytes();
    let Some(start) = page.windows(refresh.len()).position(|part| part == refresh) else {
        return;
    };
    let from = start.saturating_add(refresh.len());
    let Some(content) = page.get(from..).and_then(|rest| {
        let length = rest.iter().position(|byte| *byte == b'\'')?;
        String::from_utf8(rest.get(..length)?.to_vec()).ok()
    }) else {
        return;
    };
    let (seconds, to) = content.split_once(";url=").unwrap_or((&content, ""));
    // The address is escaped for an attribute already.
    let ours = format!("<meta name='folio-again' content='{seconds}' data-to='{to}");
    page.splice(start..from.saturating_add(content.len()), ours.into_bytes());
}

/// A redirect as the script gets it: where it leads, for it to go there.
pub fn redirect(answer: Response) -> Response {
    Response {
        to: answer.location,
        ..Response::no_content()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(response: &Response) -> String {
        String::from_utf8(response.to_bytes()).unwrap()
    }

    /// What a browser takes for the script of a page.
    fn script_of(page: &str) -> &str {
        let (_, rest) = page.split_once("<script>").unwrap();
        rest.split_once("</script>").unwrap().0
    }

    #[test]
    fn base64_is_the_one_everybody_uses() {
        for (bytes, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(bytes.as_bytes()), expected);
        }
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
        // The hash browsers and `openssl dgst -sha256` give for a known script.
        assert_eq!(
            base64(&Sha256::digest("alert('Hello, world.');")),
            "qznLcsROx4GACP2dm0UCKCzCG+HiZ1guq6ZZDob/Tng="
        );
    }

    #[test]
    fn the_policy_allows_the_very_script_that_stands_in_the_page_and_nothing_else() {
        let page = page(Response::html("<html><body><p>Il faro</p></body></html>\n".into()));
        let sent = text(&page);
        let (head, body) = sent.split_once("\r\n\r\n").unwrap();
        let hash = base64(&Sha256::digest(script_of(body)));
        assert!(head.contains(&format!("; connect-src 'self'; script-src 'sha256-{hash}'\r\n")), "{head}");
        assert_eq!(head.matches("Content-Security-Policy").count(), 1);
        assert!(!head.contains("script-src 'unsafe") && !head.contains("frame-src"));
        assert!(head.contains("\r\nX-Folio-Offline: 1\r\n"));
        assert!(head.ends_with(&format!("Content-Length: {}", body.len())));
        assert!(body.starts_with("<html><body><p>Il faro</p><script>"));
        assert!(body.ends_with("</script>\n</body></html>\n"));
    }

    #[test]
    fn every_page_has_the_same_policy_whatever_it_had_before() {
        let own = Response {
            csp: Some("default-src 'none'; img-src data:".into()),
            ..Response::html("<body></body>".into())
        };
        let framing = Response::framing("<body></body>".into(), "https://kb.example");
        for response in [own, framing] {
            let sent = text(&page(response));
            assert!(sent.contains(&format!("Content-Security-Policy: {}\r\n", policy())), "{sent}");
        }
    }

    #[test]
    fn the_script_goes_to_the_end_also_in_a_page_that_talks_about_the_end_or_has_none() {
        let two = page(Response::html("<body><pre></body></pre></body></html>".into()));
        let body = String::from_utf8(two.body).unwrap();
        assert!(body.starts_with("<body><pre></body></pre><script>"), "{body}");
        let none = page(Response::html("<p>Offline".into()));
        assert!(String::from_utf8(none.body).unwrap().starts_with("<p>Offline<script>"));
    }

    #[test]
    fn the_browser_finds_no_refresh_and_the_script_finds_its_seconds_and_address() {
        for (before, after) in [
            (
                "<meta http-equiv='refresh' content='10;url=/t/home?v=more&amp;r=1'>",
                "<meta name='folio-again' content='10' data-to='/t/home?v=more&amp;r=1'>",
            ),
            (
                "<meta http-equiv='refresh' content='10'>",
                "<meta name='folio-again' content='10' data-to=''>",
            ),
        ] {
            let page = page(Response::html(format!("<head>{before}\n</head><body></body>")));
            let body = String::from_utf8(page.body).unwrap();
            assert!(body.starts_with(&format!("<head>{after}\n</head>")), "{body}");
            assert!(!body.contains("http-equiv"));
        }
        // One that is cut short is left alone.
        let cut = page(Response::html("<meta http-equiv='refresh' content='10".into()));
        assert!(String::from_utf8(cut.body).unwrap().starts_with("<meta http-equiv="));
    }

    #[test]
    fn a_redirect_tells_the_script_the_whole_address() {
        for to in ["/t/kept/1/k/books/d/a?p=3#kbr-view", "https://notes.example/s/x"] {
            let sent = text(&redirect(Response::see_other(to.into())));
            assert!(sent.starts_with("HTTP/1.1 204 No Content\r\n"), "{sent}");
            assert!(sent.contains(&format!("\r\nX-Folio-To: {to}\r\n")), "{sent}");
            assert!(!sent.contains("\r\nLocation:"), "{sent}");
        }
    }

    #[test]
    fn the_script_can_stand_in_a_page() {
        // Any of these would end it early or hide what follows.
        for bad in ["</", "<!--", "<script", "\r"] {
            assert!(!SCRIPT.contains(bad), "{bad:?}");
        }
        assert!(SCRIPT.is_ascii());
        assert!(!SCRIPT.contains("http"), "it names no address");
    }
}
