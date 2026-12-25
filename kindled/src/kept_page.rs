//! What a site of the owner's is without a network: the kept copies of its
//! documents (kept.rs), under the same paths as on the site, so that the
//! links and forms in the pages work as they are. Each is a whole page with
//! Folio's header in it. The site itself is shown in a frame, but any new frame
//! makes the browser ask the system for a connection.
//!
//! ```text
//! GET  /<token>/kept/<n>/                        what is kept
//! GET  /<token>/kept/<n>/k/<kb>/d/<id>[?p=3]     a page; without `p` his place
//! GET  /<token>/kept/<n>/k/<kb>/d/<id>/contents
//! GET  /<token>/kept/<n>/k/<kb>/d/<id>/comments  a form to write one
//! POST .../turn  .../mark  .../comment  .../comment/<id>/reply
//! ```
//!
//! Every other address below `/<token>/kept/<n>/` is one line and a way back,
//! and every other POST the uniform 404. home.rs has checked the token, the
//! link, that no child is reading, and for a POST where it comes from.
//!
//! When the network is back, whatever is tapped here leads to the page around
//! the site (`/<token>/site/<n>?at=...`), at the same place ([`Place`]). No page
//! of this file has the site's address.
//!
//! A kept page is sent as it came. Strings are put into it at fixed places
//! ([`dress`]); what is not found there is not touched, so a page of a newer kb
//! still shows, without the extra.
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

use crate::config::{Config, HomeLink};
use crate::home_http::{Form, Response};
use crate::home_page::{
    escape_html, local_time, month_name, site_header, valid_id, SiteView, CONNECT_REFRESH_SECS,
};
use crate::kept::{self, Kept, Open, Shelf, Unkept, What, PLAIN_SIZE};
use crate::network::{self, Network};

/// The rules of Folio's part of a kept page.
const KEPT_CSS: &str = include_str!("kept.css");

/// The lengths the site takes, in characters.
const MAX_TEXT: usize = 4000;
const MAX_QUOTE: usize = 500;

/// A request for a kept page.
pub struct Visit<'a> {
    pub config: &'a Config,
    pub token: &'a str,
    pub link: &'a HomeLink,
    /// The device stands still: nothing may be written.
    pub halted: bool,
    /// The browser's bars are away, so the page needs a header.
    pub full: bool,
}

/// What an address is about. `kb` and `id` are those of a document in the
/// list, never the request's own.
enum Spot<'a> {
    Start,
    Page(&'a str, &'a str),
    Contents(&'a str, &'a str),
    Comments(&'a str, &'a str),
    /// A page of the site that is never kept.
    OnSite(String),
    Unknown,
}

fn spot<'a>(kept: &'a Kept, path: &[&str]) -> Spot<'a> {
    let (kb, id, rest) = match path {
        [] | [""] => return Spot::Start,
        ["search" | "comments"] => return Spot::OnSite(path.concat()),
        ["k", kb, rest @ ("" | "search")] => {
            return match kept.docs.iter().find(|doc| doc.kb == *kb) {
                Some(doc) => Spot::OnSite(format!("k/{}/{rest}", doc.kb)),
                None => Spot::Unknown,
            }
        }
        ["k", kb, "d", id, rest @ ..] => (kb, id, rest),
        _ => return Spot::Unknown,
    };
    match (kept.doc(kb, id), rest) {
        (Some(doc), []) => Spot::Page(&doc.kb, &doc.id),
        (Some(doc), ["contents"]) => Spot::Contents(&doc.kb, &doc.id),
        (Some(doc), ["comment" | "comments"]) => Spot::Comments(&doc.kb, &doc.id),
        _ => Spot::Unknown,
    }
}

/// A number from a request, counted from 1.
fn number(form: &Form, key: &str) -> Option<u32> {
    form.get(key)?.parse::<u32>().ok().filter(|number| *number >= 1)
}

/// A place in the kept documents, which is the same place on the site. Made
/// from the list and from numbers, never from the text of a request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Place {
    /// The path below the site or below the copies; empty: the start.
    tail: String,
    /// `p`, a page, or `s`, a section.
    number: Option<(&'static str, u32)>,
    /// Where the last page ends.
    end: bool,
}

impl Place {
    fn of(spot: &Spot, form: &Form) -> Place {
        let plain = |tail: String| Place { tail, ..Place::default() };
        let with = |tail: String, key: &'static str| Place {
            number: number(form, key).map(|number| (key, number)),
            ..plain(tail)
        };
        match spot {
            Spot::Start | Spot::Unknown => Place::default(),
            Spot::Page(kb, id) => Place {
                end: form.get("end") == Some("1"),
                ..with(format!("k/{kb}/d/{id}"), "p")
            },
            Spot::Contents(kb, id) => plain(format!("k/{kb}/d/{id}/contents")),
            Spot::Comments(kb, id) => with(format!("k/{kb}/d/{id}/comments"), "s"),
            Spot::OnSite(tail) => plain(tail.clone()),
        }
    }

    /// The one that `at` and its companions name, as [`Place::fields`] wrote
    /// them. What is in no list is the start.
    fn asked(kept: &Kept, form: &Form) -> Place {
        let path: Vec<&str> = form.get("at").unwrap_or_default().split('/').collect();
        Place::of(&spot(kept, &path), form)
    }

    fn page(document: &str, page: u32) -> Place {
        Place { tail: document.to_string(), number: Some(("p", page)), end: false }
    }

    /// The path with its query and its fragment.
    fn path(&self) -> String {
        let query = self.number.map_or_else(String::new, |(key, number)| format!("?{key}={number}"));
        let end = if self.end { "#kbr-end" } else { "" };
        format!("{}{query}{end}", self.tail)
    }

    /// The place as fields for [`Place::asked`]; none for the start.
    fn fields(&self) -> Vec<(&'static str, String)> {
        if self.tail.is_empty() {
            return Vec::new();
        }
        let mut fields = vec![("at", self.tail.clone())];
        fields.extend(self.number.map(|(key, number)| (key, number.to_string())));
        if self.end {
            fields.push(("end", "1".to_string()));
        }
        fields
    }
}

// ---- the page around the site --------------------------------------------------------------

/// `/<token>/site/<n>` at `place`.
fn site_at(token: &str, link: &HomeLink, place: &Place) -> String {
    let query: Vec<String> =
        place.fields().iter().map(|(key, value)| format!("{key}={value}")).collect();
    let joint = if query.is_empty() { "" } else { "?" };
    format!("/{token}/site/{}{joint}{}", link.number, query.join("&"))
}

/// The page around the site at the place a form of ours names, in the fields
/// of `Turn on Wi-Fi`.
pub fn site_address(config: &Config, token: &str, link: &HomeLink, form: &Form) -> String {
    let kept = Shelf::of(config, link).list().unwrap_or_default();
    site_at(token, link, &Place::asked(&kept, form))
}

/// The link as the frame shows it for `/<token>/site/<n>?<query>`: at the place
/// he had in the copies, else as it is.
pub fn link_at(config: &Config, link: &HomeLink, query: &str) -> HomeLink {
    let shelf = Shelf::of(config, link);
    let place = placed(config, &shelf, query);
    if place == Place::default() {
        return link.clone();
    }
    HomeLink { url: shelf.on_site(&place.path()), ..link.clone() }
}

/// The same place in the copies; `None` when nothing is kept of the link.
pub fn copies_at(config: &Config, token: &str, link: &HomeLink, query: &str) -> Option<String> {
    let start = kept::start(config, link.number)?;
    let place = placed(config, &Shelf::of(config, link), query);
    Some(format!("/{token}/{start}{}", place.path()))
}

fn placed(config: &Config, shelf: &Shelf, query: &str) -> Place {
    if query.is_empty() || !network::enabled(config) {
        return Place::default();
    }
    let form = Form::parse(query).unwrap_or_default();
    Place::asked(&shelf.list().unwrap_or_default(), &form)
}

// ---- answers -------------------------------------------------------------------------------

/// `GET` of anything below `/<token>/kept/<n>`.
pub fn page(visit: &Visit, path: &[&str], query: &str) -> Response {
    let shelf = Shelf::of(visit.config, visit.link);
    let kept = shelf.list().unwrap_or_default();
    let form = Form::parse(query).unwrap_or_default();
    let spot = spot(&kept, path);
    let place = Place::of(&spot, &form);
    if kept::online(visit.config, visit.link, visit.halted) {
        return Response::see_other(site_at(visit.token, visit.link, &place));
    }
    let top = header(visit, &place);
    let kept_page = match spot {
        Spot::Start => Some(start_page(visit, &top, &shelf, &kept)),
        Spot::Page(kb, id) => {
            shelf.open(kb, id).and_then(|open| copy(visit, &top, &shelf, &open, &form, false))
        }
        Spot::Contents(kb, id) => {
            shelf.open(kb, id).and_then(|open| copy(visit, &top, &shelf, &open, &form, true))
        }
        Spot::Comments(kb, id) => shelf.open(kb, id).map(|open| {
            let mut draft = Draft::asked(&form);
            if draft.v.is_empty() {
                draft.v = open.edition.v.clone();
            }
            comment_page(visit, &top, &open, &draft, None)
        }),
        Spot::OnSite(_) | Spot::Unknown => None,
    };
    kept_page.unwrap_or_else(|| needs_network(visit, &top, kept.size(), None))
}

/// `POST` below `/<token>/kept/<n>`: one of the four things that can be done
/// to a kept document. `None` for everything else.
pub fn act(visit: &Visit, path: &[&str], form: &Form) -> Option<Response> {
    let ["k", kb, "d", id, verb @ ..] = path else {
        return None;
    };
    let shelf = Shelf::of(visit.config, visit.link);
    let open = shelf.open(kb, id)?;
    let document = format!("k/{}/d/{}", open.doc.kb, open.doc.id);
    let pages = open.edition.pages;
    let start = Place { tail: document.clone(), ..Place::default() };
    let comments = |section: Option<u32>| Place {
        tail: format!("{document}/comments"),
        number: section.map(|section| ("s", section)),
        end: false,
    };
    // Where the site leads after it, and where the kept pages do.
    let (what, there, here) = match verb {
        ["turn"] => {
            let from = number(form, "from")?;
            if from > pages {
                // The numbers of an older copy: nothing is marked.
                return Some(to(visit, &start.path()));
            }
            let v = form.get("v").filter(|v| valid_id(v))?.to_string();
            let what = What::Turn { from, v };
            if from == pages {
                (what, Place { end: true, ..Place::page(&document, pages) }, Place::default())
            } else {
                let next = Place::page(&document, from.saturating_add(1));
                (what, next.clone(), next)
            }
        }
        ["mark"] => {
            let read = match form.get("to")? {
                "read" => true,
                "unread" => false,
                _ => return None,
            };
            let from = number(form, "from").unwrap_or(1).min(pages);
            let same = Place::page(&document, from);
            (What::Mark { read, from }, same.clone(), same)
        }
        ["comment"] => {
            let draft = Draft::written(form);
            let there = comments(draft.section);
            if let Some(problem) = draft.problem() {
                let top = header(visit, &there);
                return Some(comment_page(visit, &top, &open, &draft, Some(problem)));
            }
            let what = What::Comment {
                text: draft.text,
                quote: draft.quote,
                section: draft.section,
                v: draft.v,
            };
            (what, there, start.clone())
        }
        ["comment", comment, "reply"] if valid_id(comment) => {
            let draft = Draft::written(form);
            if let Some(problem) = draft.problem() {
                return Some(line(visit, &header(visit, &start), open.size, problem, Some(&document)));
            }
            let what = What::Reply { to: comment.to_string(), text: draft.text };
            (what, comments(None), start.clone())
        }
        _ => return None,
    };
    let top = header(visit, &start);
    if visit.halted {
        let text = "Folio is paused on this Kindle. Nothing was changed.";
        return Some(line(visit, &top, open.size, text, Some(&document)));
    }
    if let Err(why) = shelf.record(&open, what) {
        let text = match why {
            Unkept::Full => "Too much is waiting to be sent already. Nothing was kept.",
            Unkept::Failed => "The Kindle could not keep this. Nothing was changed.",
        };
        if *verb == ["comment"] {
            return Some(comment_page(visit, &top, &open, &Draft::written(form), Some(text)));
        }
        return Some(line(visit, &top, open.size, text, Some(&document)));
    }
    if kept::online(visit.config, visit.link, visit.halted) {
        return Some(Response::see_other(site_at(visit.token, visit.link, &there)));
    }
    Some(to(visit, &here.path()))
}

/// The address of a kept page; `tail` as on the site.
fn address(visit: &Visit, tail: &str) -> String {
    format!("/{}/kept/{}/{tail}", visit.token, visit.link.number)
}

fn to(visit: &Visit, tail: &str) -> Response {
    Response::see_other(address(visit, tail))
}

// ---- Folio's part of a page -----------------------------------------------------------------

/// What Folio puts at the top of a kept page: its header, when the window is
/// without the browser's bars, and in airplane mode the way out of it. The
/// rules are in kept.css. Every name in them is our own, because the page
/// comes with the rules of the site.
fn header(visit: &Visit, place: &Place) -> String {
    let header = if visit.full {
        // The header of the page around the site, under names of our own.
        let header = site_header(visit.token, visit.link).replace("class='f", "class='fo-");
        format!("{header}<div class='fo-s'></div>\n")
    } else {
        String::new()
    };
    let wifi = wifi(visit.config, visit.token, visit.link, place);
    let wifi = if wifi.is_empty() {
        wifi
    } else {
        format!("<div class='fo-w'><span>These are copies.</span>{wifi}</div>\n")
    };
    let again = if network::connecting(visit.config) {
        look_again(visit.token, visit.link, place)
    } else {
        String::new()
    };
    format!("\n<style>{KEPT_CSS}</style>\n{header}{wifi}{again}")
}

/// A page on which the Kindle connects goes to the site by itself once it is
/// there: the address leads back to the copy until then. Not a page on which a
/// comment is being written.
fn look_again(token: &str, link: &HomeLink, place: &Place) -> String {
    if place.tail.split('/').next_back() == Some("comments") {
        return String::new();
    }
    let to = escape_html(&site_at(token, link, place));
    format!("<meta http-equiv='refresh' content='{CONNECT_REFRESH_SECS};url={to}'>\n")
}

/// `Turn on Wi-Fi` in airplane mode, which leads back to `place`; nothing when
/// the Kindle connects by itself.
fn wifi(config: &Config, token: &str, link: &HomeLink, place: &Place) -> String {
    if network::connecting(config) {
        return "<b>Connecting\u{2026}</b>".to_string();
    }
    if network::state(config) != Network::Airplane {
        return String::new();
    }
    let fields: String = place
        .fields()
        .iter()
        .map(|(key, value)| format!("<input type='hidden' name='{key}' value='{}'>", escape_html(value)))
        .collect();
    format!(
        "<form method='post' action='/{token}/wifi'><input type='hidden' name='l' value='{}'>{fields}\
         <button type='submit'>Turn on Wi-Fi</button></form>",
        link.number
    )
}

// ---- a page of the copy ------------------------------------------------------------------

/// A page of a kept document, or its contents page. `fs` and `at` in the
/// address are the site's own: another text size, chosen at the end of a page.
/// `None` when the page is not there.
fn copy(
    visit: &Visit,
    top: &str,
    shelf: &Shelf,
    open: &Open,
    form: &Form,
    contents: bool,
) -> Option<Response> {
    let document = format!("k/{}/d/{}", open.doc.kb, open.doc.id);
    let page = number(form, "p").unwrap_or(open.place().page).clamp(1, open.edition.pages.max(1));
    let here = if contents {
        format!("{document}/contents")
    } else {
        format!("{document}?p={page}")
    };
    if let Some(size) = number(form, "fs")
        .and_then(|size| u8::try_from(size).ok())
        .filter(|size| *size <= 5)
    {
        shelf.set_size(size);
        let end = if form.get("at") == Some("end") { "#kbr-view" } else { "" };
        return Some(to(visit, &format!("{here}{end}")));
    }
    if form.get("am").is_some() {
        return Some(needs_network(visit, top, open.size, Some(&here)));
    }
    let html = shelf.text(open, (!contents).then_some(page))?;
    let query = if contents { String::new() } else { format!("p={page}&amp;") };
    let extras = Dress {
        size: open.size,
        query,
        id: open.doc.id.clone(),
        v: open.edition.v.clone(),
        mark: open.doc.own_mark(),
        top: format!("{top}{}", top_line(open)),
        bottom: waiting_texts(open),
    };
    Some(Response::kept(dress(html, &extras)))
}

/// What is put into a kept page.
struct Dress {
    size: u8,
    /// The part of the page's own query that a link to another size keeps.
    query: String,
    /// The document and its version, for the links to a comment on a section.
    id: String,
    v: String,
    /// His mark by what he did here: the copy may still offer the old one.
    mark: Option<bool>,
    top: String,
    bottom: String,
}

/// Puts strings into a kept page, each at a place the site's pages have
/// (`reader_render.rs` of kb). The text of a document cannot contain them:
/// markup in it is escaped or cleaned by the site.
fn dress(html: String, dress: &Dress) -> String {
    let mut html = without_metas(&html).replacen("<head>", &format!("<head>\n{METAS}"), 1);
    if valid_id(&dress.v) {
        // The number of a section means something only in this version.
        html = html.replace(
            &format!("{}/comments?s=", dress.id),
            &format!("{}/comments?v={}&amp;s=", dress.id, dress.v),
        );
    }
    let mut top = dress.top.clone();
    if dress.size != PLAIN_SIZE {
        let size = dress.size;
        html = html
            .replacen(
                r#"<html lang="en" class="f3""#,
                &format!(r#"<html lang="en" class="f{size}""#),
                1,
            )
            // The size he has is black, and the one the page came in a link.
            .replacen(
                r#"<span class="cur s3" aria-current="true" aria-label="Text size 3 of 5 (current)">A</span>"#,
                &format!(
                    r#"<a class="s3" href="?{}fs=3&amp;at=end" aria-label="Text size 3 of 5">A</a>"#,
                    dress.query
                ),
                1,
            );
        top.push_str(&format!("<style>.vw .s{size}{{background:#000;color:#fff}}</style>\n"));
    }
    if let Some(read) = dress.mark {
        let (offer, other) = if read { ("read", "unread") } else { ("unread", "read") };
        let field = |to: &str| format!(r#"<input type="hidden" name="to" value="{to}">"#);
        if html.contains(&field(offer)) {
            html = html.replacen(&field(offer), &field(other), 1).replacen(
                &format!(">Mark as {offer}</button>"),
                &format!(">Mark as {other}</button>"),
                1,
            );
        }
    }
    if let Some(end) = html.rfind("</body>") {
        html.insert_str(end, &dress.bottom);
    }
    // The end of the tag, whatever attributes it has.
    let body = html
        .find("<body")
        .and_then(|start| html.get(start..)?.find('>').map(|end| start.saturating_add(end)))
        .map(|end| end.saturating_add(1));
    if let Some(body) = body {
        html.insert_str(body, &top);
    }
    html
}

/// The two a kept page needs.
const METAS: &str = "<meta charset=\"utf-8\">\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n";

/// `html` without its `<meta>` and `<base>` tags. The page is shown from our own
/// address, and a tag of these could hide where its forms come from, which
/// home.rs asks (`pressed_in_a_copy`), tell another site our address, or load
/// something else in its place. Without one the browser goes by our own
/// `Referrer-Policy`.
///
/// A blank stays for each tag, so that no new one grows together from what
/// stood around it. A `>` inside a value ends the tag too early: the rest is
/// text then, and no tag.
fn without_metas(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut done = 0usize;
    for (start, _) in lower.match_indices('<') {
        let name = lower.get(start.saturating_add(1)..).unwrap_or_default();
        let after = name.strip_prefix("meta").or_else(|| name.strip_prefix("base"));
        let is_one = after.is_some_and(|after| {
            after.is_empty() || after.starts_with(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
        });
        if start < done || !is_one {
            continue;
        }
        out.push_str(html.get(done..start).unwrap_or_default());
        out.push(' ');
        done = name.find('>').map_or(html.len(), |end| start.saturating_add(end).saturating_add(2));
    }
    out.push_str(html.get(done..).unwrap_or_default());
    out
}

/// "Offline copy of 25 Dec, 10:55 · 1 comment waiting to be sent"
fn top_line(open: &Open) -> String {
    let written = open.waiting.iter().filter(|action| action.what.text().is_some()).count();
    let waiting = match written {
        0 => String::new(),
        1 => " \u{b7} 1 comment waiting to be sent".to_string(),
        count => format!(" \u{b7} {count} comments waiting to be sent"),
    };
    format!(
        "<p style=\"margin:0 0 6px;font:14px/20px sans-serif\">Offline copy of {}{waiting}</p>\n",
        when(open.edition.fetched)
    )
}

/// What he wrote and what is still here of it, for the end of a page.
fn waiting_texts(open: &Open) -> String {
    let texts: String = open
        .waiting
        .iter()
        .filter_map(|action| action.what.text())
        .map(|text| {
            format!(
                "<p style=\"margin:10px 0 0;white-space:pre-wrap;overflow-wrap:break-word\">{}</p>\n",
                escape_html(text)
            )
        })
        .collect();
    if texts.is_empty() {
        return texts;
    }
    format!(
        "<div style=\"margin:28px 0 0;border-top:2px solid #000;padding:12px 0\">\n\
         <b>Waiting to be sent</b>\n{texts}</div>\n"
    )
}

/// `25 Dec, 10:55`
fn when(ts: i64) -> String {
    local_time(ts).map_or_else(String::new, |at| {
        format!("{} {}, {:02}:{:02}", at.day, month_name(at.month), at.hour, at.minute)
    })
}

// ---- pages of our own between the copies -----------------------------------------------------

const CSS: &str = "body{margin:0;padding:14px 18px;font-family:Georgia,serif;font-size:1rem;line-height:1.5;\
color:#000;background:#fff;overflow-wrap:break-word}\n\
h1{margin:0 0 8px;font-size:1.4rem;line-height:1.2}\n\
a{color:#000}\n\
ul{list-style:none;margin:18px 0;padding:0;border-top:1px solid #000}\n\
li{border-bottom:1px solid #000}\n\
li a{display:block;padding:12px 0;text-decoration:none}\n\
small{display:block;font:.8rem/1.4 sans-serif}\n\
label{display:block;margin:14px 0 0;font:.8rem/1.4 sans-serif}\n\
textarea{display:block;box-sizing:border-box;width:100%;margin:4px 0 0;border:2px solid #000;border-radius:0;\
padding:8px;background:#fff;color:#000;font:1rem/1.4 Georgia,serif}\n\
button,.back{display:inline-block;box-sizing:border-box;min-height:48px;margin:16px 0 0;border:2px solid #000;\
padding:8px 20px;background:#fff;color:#000;font:1rem/1.6 Georgia,serif;text-decoration:none}\n\
.note{border:2px solid #000;padding:10px 12px;font-weight:bold}\n";

/// A page of ours, in the size the site's pages have.
fn sheet(top: &str, size: u8, body: &str) -> Response {
    let px = match size {
        1 => 16,
        2 => 18,
        4 => 23,
        5 => 27,
        _ => 20,
    };
    Response::kept(format!(
        "<!doctype html>\n<html lang='en'>\n<head>\n<meta charset='utf-8'>\n\
         <meta name='viewport' content='width=device-width, initial-scale=1'>\n\
         <title>Offline</title>\n<style>html{{font-size:{px}px}}\n{CSS}</style>\n</head>\n\
         <body>{top}{body}</body>\n</html>\n"
    ))
}

/// One line and a way back: to `back`, a kept page, or to the start.
fn line(visit: &Visit, top: &str, size: u8, text: &str, back: Option<&str>) -> Response {
    let label = if back.is_some() { "Back to the document" } else { "Kept documents" };
    let href = escape_html(&address(visit, back.unwrap_or_default()));
    let body = format!("<p>{text}</p>\n<p><a class='back' href='{href}'>{label}</a></p>\n");
    sheet(top, size, &body)
}

fn needs_network(visit: &Visit, top: &str, size: u8, back: Option<&str>) -> Response {
    line(visit, top, size, "This needs a network.", back)
}

/// The start: what is kept, where he is in it, and how old it is.
fn start_page(visit: &Visit, top: &str, shelf: &Shelf, kept: &Kept) -> Response {
    let size = kept.size();
    if kept.refused {
        return sheet(top, size, &format!("<h1>Offline</h1>\n<p>{REFUSED}</p>\n"));
    }
    let documents = shelf.documents();
    if documents.is_empty() {
        return sheet(top, size, &format!("<h1>Offline</h1>\n<p>{NOTHING}</p>\n"));
    }
    let rows: String = documents
        .iter()
        .map(|(doc, edition)| {
            let place = doc.place(edition.pages);
            let pages = edition.pages;
            let state = if place.read {
                "Read".to_string()
            } else if place.page <= 1 {
                match pages {
                    1 => "1 page".to_string(),
                    _ => format!("{pages} pages"),
                }
            } else {
                let done = place.page.saturating_sub(1).saturating_mul(100);
                let percent = done.checked_div(pages).unwrap_or(0);
                format!("Page {} of {pages} \u{b7} {percent}%", place.page)
            };
            let title = if doc.title.is_empty() { "Untitled" } else { doc.title.as_str() };
            format!(
                "<li><a href='{}'><b>{}</b><small>{state} \u{b7} copy of {}</small></a></li>\n",
                escape_html(&address(visit, &format!("k/{}/d/{}", doc.kb, doc.id))),
                escape_html(title),
                when(edition.fetched)
            )
        })
        .collect();
    let waiting = match shelf.waiting() {
        0 => String::new(),
        1 => " One thing is waiting.".to_string(),
        count => format!(" {count} things are waiting."),
    };
    sheet(
        top,
        size,
        &format!(
            "<h1>Offline</h1>\n<p>These documents are on the Kindle. What you do in them is sent by \
             itself when there is a network.{waiting}</p>\n<ul>\n{rows}</ul>\n"
        ),
    )
}

// ---- a comment -----------------------------------------------------------------------------

/// A comment on its way through our form.
#[derive(Default)]
struct Draft {
    section: Option<u32>,
    /// The version of the document whose section it is. The copy may be a newer
    /// one by the time the form comes back; without a version the comment is on
    /// the whole document.
    v: String,
    quote: String,
    text: String,
}

impl Draft {
    /// What the link in the page asked for: a comment on a section, or on the
    /// whole document.
    fn asked(form: &Form) -> Draft {
        let v = form.get("v").filter(|v| valid_id(v)).unwrap_or_default().to_string();
        Draft { section: number(form, "s"), v, ..Draft::default() }
    }

    fn written(form: &Form) -> Draft {
        let field = |key: &str| form.get(key).unwrap_or_default().trim().to_string();
        Draft { quote: field("quote"), text: field("text"), ..Draft::asked(form) }
    }

    fn problem(&self) -> Option<&'static str> {
        if self.text.is_empty() {
            return Some("There is no text yet. Nothing was kept.");
        }
        (self.text.chars().count() > MAX_TEXT || self.quote.chars().count() > MAX_QUOTE)
            .then_some("This is too long. Nothing was kept.")
    }
}

/// Our own form for a comment. Its two fields together stay below what a
/// request may carry (`home_http::MAX_COMMENT_BODY`), also in a script whose
/// letters take nine bytes each in a form.
fn comment_page(
    visit: &Visit,
    top: &str,
    open: &Open,
    draft: &Draft,
    problem: Option<&str>,
) -> Response {
    let document = format!("k/{}/d/{}", open.doc.kb, open.doc.id);
    let note = problem.map_or_else(String::new, |text| format!("<p class='note'>{text}</p>\n"));
    let section = draft.section.map_or_else(String::new, |section| {
        format!(
            "<input type='hidden' name='s' value='{section}'>\n\
             <input type='hidden' name='v' value='{}'>\n",
            escape_html(&draft.v)
        )
    });
    let about = match draft.section {
        Some(_) => "Your comment on this section",
        None => "Your comment",
    };
    let body = format!(
        "<h1>{title}</h1>\n{note}<p>The comments need a network. What you write here is kept, and sent by \
         itself.</p>\n<form id='kbr-comment-form' method='post' action='{action}'>\n{section}\
         <label>{about}<textarea name='text' rows='6' maxlength='1400' required>{text}</textarea></label>\n\
         <label>Passage you are commenting on (optional)<textarea name='quote' rows='2' maxlength='300'>{quote}\
         </textarea></label>\n<button type='submit'>Keep comment</button>\n</form>\n{waiting}\
         <p><a class='back' href='{back}'>Back to the document</a></p>\n",
        title = escape_html(&open.doc.title),
        action = escape_html(&address(visit, &format!("{document}/comment"))),
        text = escape_html(&draft.text),
        quote = escape_html(&draft.quote),
        waiting = waiting_texts(open),
        back = escape_html(&address(visit, &document)),
    );
    sheet(top, open.size, &body)
}

// ---- in the page around the site ------------------------------------------------------------

const NOTHING: &str = "This site needs a network. Nothing of it is on this Kindle yet.";
const REFUSED: &str = "This link is no longer valid: it was revoked or has expired. \
                       Its copies on this Kindle are deleted.";

/// The rules of a line above the site's frame (`nt`), and of what stands in its
/// place (`no`).
const NOTE_CSS: &str = "<style>\
.nt{position:absolute;top:50px;left:0;right:0;height:56px;display:flex;align-items:center;\
padding:0 20px;border-bottom:1px solid #000;font:14px/18px sans-serif}\
.nt~iframe{top:106px;height:calc(100% - 106px)}\
.no{padding:90px 40px 0;font:18px/26px serif;text-align:center}\
.no button,.no b{display:block;margin:28px auto 0}\
.no button{width:auto;height:44px;padding:0 16px;border:2px solid #000;font:bold 15px sans-serif}\
</style>\n";

/// What stands below the header when the site cannot be reached and nothing is
/// kept of it.
pub fn nothing_view(config: &Config, token: &str, link: &HomeLink) -> SiteView {
    let text = if kept::refused(config, link) { REFUSED } else { NOTHING };
    let wifi = wifi(config, token, link, &Place::default());
    SiteView {
        note: format!("{NOTE_CSS}<div class='no'><p>{text}</p>{wifi}</div>\n"),
        frame: None,
        refresh: network::connecting(config).then_some(CONNECT_REFRESH_SECS),
    }
}

/// The site with a line above it that says the link is not valid. The site is
/// still shown: kb gives the same answer when only its offline part is gone.
pub fn refused_view(link: &HomeLink) -> SiteView {
    SiteView {
        note: format!("{NOTE_CSS}<div class='nt'>{REFUSED}</div>\n"),
        ..SiteView::of(link)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kept::tests::{sent, Kindle, Paper, FARO, SECRET, TIDES, VERSION};
    use crate::network::pretend;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn visit(kindle: &Kindle) -> Visit<'_> {
        Visit { config: &kindle.config, token: TOKEN, link: kindle.link(), halted: false, full: true }
    }

    /// The address `tail` below `/<token>/kept/1/`, opened.
    fn get(kindle: &Kindle, tail: &str) -> Response {
        let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
        let path: Vec<&str> = path.split('/').collect();
        page(&visit(kindle), &path, query)
    }

    fn post(kindle: &Kindle, tail: &str, body: &str) -> Option<Response> {
        let path: Vec<&str> = tail.split('/').collect();
        act(&visit(kindle), &path, &Form::parse(body).unwrap())
    }

    fn text(response: &Response) -> String {
        assert_eq!(response.status, 200, "{:?}", response.location);
        String::from_utf8(response.body.clone()).unwrap()
    }

    fn location(response: Response) -> String {
        assert_eq!(response.status, 303);
        response.location.unwrap()
    }

    /// Where an answer leads, below `/<token>/kept/1/`.
    fn kept_at(response: Option<Response>) -> String {
        let location = location(response.expect("one of the forms"));
        location.strip_prefix(&format!("/{TOKEN}/kept/1/")).expect("a kept page").to_string()
    }

    /// The address in the frame of the page around the site that an answer
    /// leads to.
    fn framed_at(kindle: &Kindle, response: Response) -> String {
        let location = location(response);
        assert!(!location.contains(SECRET), "{location}");
        let place = location.strip_prefix(&format!("/{TOKEN}/site/1")).expect("the site's page");
        link_at(&kindle.config, kindle.link(), place.strip_prefix('?').unwrap_or(place)).url
    }

    fn at(paper: &Paper) -> String {
        format!("k/books/d/{}", paper.id)
    }

    fn turn(from: u32) -> String {
        format!("from={from}&v={VERSION}")
    }

    #[test]
    fn an_evening_without_a_network_reaches_the_site_in_order_and_once() {
        let kindle = Kindle::with("evening", &[FARO, TIDES]);
        pretend(Some(Network::Airplane));
        let (faro, tides) = (at(&FARO), at(&TIDES));

        let start = text(&get(&kindle, ""));
        assert!(start.contains("<b>Il faro</b><small>Page 3 of 21 \u{b7} 9% \u{b7} copy of "), "{start}");
        assert!(start.contains("<b>Tides &amp; moons</b><small>Page 2 of 2 \u{b7} 50%"), "{start}");
        assert!(start.contains(&format!("href='/{TOKEN}/kept/1/{faro}'")), "{start}");

        // It opens at her place, and she turns five pages.
        let page = text(&get(&kindle, &faro));
        assert!(page.contains("Page 3 of 21") && page.contains("Offline copy of "), "{page}");
        assert!(!page.contains("waiting to be sent"), "{page}");
        for from in 3..8 {
            let next = kept_at(post(&kindle, &format!("{faro}/turn"), &turn(from)));
            assert_eq!(next, format!("{faro}?p={}", from + 1));
            assert!(text(&get(&kindle, &next)).contains(&format!("Page {} of 21", from + 1)));
        }
        // She finishes the other one.
        assert_eq!(kept_at(post(&kindle, &format!("{tides}/turn"), &turn(2))), "");
        assert!(text(&get(&kindle, "")).contains("<b>Tides &amp; moons</b><small>Read"));
        // She writes a comment on a section, through the page's own link.
        assert!(page.contains(&format!("{faro}/comments?v={VERSION}&amp;s=3#kbr-comment-form\"")), "{page}");
        let form = text(&get(&kindle, &format!("{faro}/comments?v={VERSION}&s=2")));
        assert!(form.contains(&format!("action='/{TOKEN}/kept/1/{faro}/comment'")), "{form}");
        assert!(form.contains("<input type='hidden' name='s' value='2'>"), "{form}");
        let kept = post(&kindle, &format!("{faro}/comment"), &format!("s=2&v={VERSION}&quote=&text=+Which+<one>%3F%0D%0A"));
        assert_eq!(kept_at(kept), faro);
        let page = text(&get(&kindle, &faro));
        assert!(page.contains("Page 8 of 21"), "{page}");
        assert!(page.contains(" \u{b7} 1 comment waiting to be sent</p>"), "{page}");
        let (_, below) = page.split_once("kbr-view").unwrap();
        assert!(below.contains("Waiting to be sent") && below.contains("Which &lt;one&gt;?"), "{below}");
        assert!(!text(&get(&kindle, &tides)).contains("waiting to be sent"));
        // And she wants to read the other one again.
        let marked = kept_at(post(&kindle, &format!("{tides}/mark"), "to=unread&from=2"));
        assert_eq!(marked, format!("{tides}?p=2"));

        kindle.restart();
        assert_eq!(kept::waiting(&kindle.config), 4);
        assert!(text(&get(&kindle, "")).contains("4 things are waiting."));
        assert!(kindle.site.seen().is_empty());

        kindle.pass();
        let seen = kindle.site.seen();
        assert_eq!(seen.len(), 5, "{seen:?}");
        let forms: Vec<String> = seen[..4].iter().map(|line| sent(line).0).collect();
        assert_eq!(
            forms,
            [
                format!("POST {faro}/turn from=7&v={VERSION}"),
                format!("POST {tides}/turn from=2&v={VERSION}"),
                format!("POST {faro}/comment s=2&v={VERSION}&quote=&text=Which%20%3Cone%3E%3F"),
                format!("POST {tides}/mark to=unread&from=2"),
            ]
        );
        assert_eq!(seen[4], "GET keep");
        kindle.pass();
        assert!(kindle.site.seen().is_empty());
        assert_eq!(kept::waiting(&kindle.config), 0);
    }

    #[test]
    fn with_the_network_back_a_tap_leads_to_the_same_place_on_the_site() {
        let kindle = Kindle::with("back", &[FARO, TIDES]);
        let on_site = |tail: &str| kindle.shelf().on_site(tail);
        let (faro, tides) = (at(&FARO), at(&TIDES));
        pretend(Some(Network::Disconnected));
        post(&kindle, &format!("{faro}/turn"), &turn(3)).unwrap();
        pretend(Some(Network::Online));
        // What waited goes first, so the site knows where she is.
        assert_eq!(framed_at(&kindle, get(&kindle, &faro)), on_site(&faro));
        assert_eq!(sent(&kindle.site.seen()[0]).0, format!("POST {faro}/turn from=3&v={VERSION}"));
        for (kept, there) in [
            (format!("{faro}?p=5&fs=4"), format!("{faro}?p=5")),
            (format!("{faro}/contents"), format!("{faro}/contents")),
            (format!("{faro}/comments?s=2"), format!("{faro}/comments?s=2")),
            ("search?q=x".into(), "search".into()),
            ("k/books/".into(), "k/books/".into()),
        ] {
            assert_eq!(framed_at(&kindle, get(&kindle, &kept)), on_site(&there), "{kept}");
        }
        // What is in no list leads to the start of the site, not elsewhere.
        for strange in ["", "k/other/", "k/books/d/nobody", "k/books/d/x@evil.example/contents", "//evil.example/"] {
            assert_eq!(framed_at(&kindle, get(&kindle, strange)), kindle.link().url, "{strange}");
        }
        assert!(kindle.site.seen().is_empty());

        // A form is sent and answered as the site would.
        let turned = post(&kindle, &format!("{faro}/turn"), &turn(4)).unwrap();
        assert_eq!(framed_at(&kindle, turned), on_site(&format!("{faro}?p=5")));
        let finished = post(&kindle, &format!("{tides}/turn"), &turn(2)).unwrap();
        assert_eq!(framed_at(&kindle, finished), on_site(&format!("{tides}?p=2#kbr-end")));
        assert_eq!(kindle.site.seen().len(), 2);
    }

    #[test]
    fn with_wifi_but_no_line_the_copies_stay() {
        let kindle = Kindle::with("line", &[FARO]);
        kindle.site.answers(&[""]);
        let next = kept_at(post(&kindle, &format!("{}/turn", at(&FARO)), &turn(3)));
        assert_eq!(next, format!("{}?p=4", at(&FARO)));
        assert!(text(&get(&kindle, &next)).contains("Page 4 of 21"));
        assert_eq!(kept::waiting(&kindle.config), 1);
    }

    #[test]
    fn what_is_not_kept_is_one_line_with_a_way_back() {
        let kindle = Kindle::with("missing", &[FARO]);
        pretend(Some(Network::Airplane));
        let faro = at(&FARO);
        for tail in [
            "search?q=moon",
            "comments",
            "k/books/",
            "k/books/d/nobody",
            "k/books/d/..",
            "k/../list.json",
            "k/books/d/0123456789AB",
            "list.json",
            "home",
            "k/books/d/0123456789ab/comments/c7",
        ] {
            let page = text(&get(&kindle, tail));
            assert!(page.contains("<p>This needs a network.</p>"), "{tail}: {page}");
            assert!(page.contains(&format!("href='/{TOKEN}/kept/1/'")), "{tail}: {page}");
        }
        // The site draws its other view itself; the way back is the document.
        let page = text(&get(&kindle, &format!("{faro}?p=4&am=1")));
        assert!(page.contains("This needs a network."), "{page}");
        assert!(page.contains(&format!("href='/{TOKEN}/kept/1/{faro}?p=4'")), "{page}");
    }

    #[test]
    fn a_kept_page_can_do_four_things_and_no_other() {
        let kindle = Kindle::with("forms", &[FARO]);
        pretend(Some(Network::Airplane));
        let faro = at(&FARO);
        let good = turn(3);
        for (tail, body) in [
            (String::new(), good.as_str()),
            ("sync".to_string(), good.as_str()),
            ("wifi".to_string(), good.as_str()),
            ("comments/seen".to_string(), ""),
            ("k/books/d/nobody/turn".to_string(), good.as_str()),
            (faro.clone(), good.as_str()),
            (format!("{faro}/comment/c7/status"), "to=resolved"),
            (format!("{faro}/comment/c7.x/reply"), "text=Yes"),
            (format!("{faro}/turn"), ""),
            (format!("{faro}/turn"), "from=0&v=1a2b3c4d"),
            (format!("{faro}/turn"), "from=3"),
            (format!("{faro}/turn"), "from=3&v=a%26to=read"),
            (format!("{faro}/mark"), "to=burnt"),
        ] {
            assert!(post(&kindle, &tail, body).is_none(), "{tail} {body}");
        }
        assert_eq!(kept::waiting(&kindle.config), 0);
        assert!(post(&kindle, &format!("{faro}/comment/c7/reply"), "text=Yes").is_some());
        assert_eq!(kept::waiting(&kindle.config), 1);
        // The page was drawn from an older copy that was longer.
        assert_eq!(kept_at(post(&kindle, &format!("{faro}/turn"), &turn(22))), faro);
        assert_eq!(kept::waiting(&kindle.config), 1);
    }

    #[test]
    fn a_comment_that_cannot_be_kept_is_still_in_the_form() {
        let kindle = Kindle::with("draft", &[FARO]);
        pretend(Some(Network::Airplane));
        let form = format!("{}/comment", at(&FARO));
        let page = text(&post(&kindle, &form, "s=4&quote=the+<light>&text=+%0A").unwrap());
        assert!(page.contains("There is no text yet."), "{page}");
        assert!(page.contains(">the &lt;light&gt;</textarea>") && page.contains("value='4'"), "{page}");
        let long = "a".repeat(MAX_TEXT + 1);
        let page = text(&post(&kindle, &form, &format!("text={long}")).unwrap());
        assert!(page.contains("This is too long.") && page.contains(&long));
        assert_eq!(kept::waiting(&kindle.config), 0);
    }

    #[test]
    fn a_text_size_chosen_here_stays_and_can_be_taken_back() {
        let kindle = Kindle::with("size", &[FARO, TIDES]);
        pretend(Some(Network::Airplane));
        let faro = at(&FARO);
        let chosen = get(&kindle, &format!("{faro}?p=4&fs=5&at=end"));
        assert_eq!(kept_at(Some(chosen)), format!("{faro}?p=4#kbr-view"));
        kindle.restart();
        let page = text(&get(&kindle, &format!("{faro}?p=4")));
        assert!(page.contains("<html lang=\"en\" class=\"f5\">"), "{page}");
        assert!(page.contains("href=\"?p=4&amp;fs=3&amp;at=end\"") && !page.contains("class=\"cur s3\""), "{page}");
        for other in [at(&TIDES), format!("{faro}/contents")] {
            assert!(text(&get(&kindle, &other)).contains("class=\"f5\""), "{other}");
        }
        assert!(text(&get(&kindle, "")).contains("html{font-size:27px}"));
        get(&kindle, &format!("{faro}?fs=3"));
        assert!(text(&get(&kindle, &faro)).contains("class=\"cur s3\""));
        // No size at all: the page, as if it had not been asked for.
        assert!(text(&get(&kindle, &format!("{faro}?fs=9"))).contains("class=\"f3\""));
    }

    #[test]
    fn a_mark_made_here_can_be_taken_back_here() {
        let kindle = Kindle::with("mark", &[FARO]);
        pretend(Some(Network::Airplane));
        let faro = at(&FARO);
        let offers = |to: &str| {
            let page = text(&get(&kindle, &faro));
            page.contains(&format!("name=\"to\" value=\"{to}\"")) && page.contains(&format!(">Mark as {to}<"))
        };
        assert!(offers("read"));
        post(&kindle, &format!("{faro}/mark"), "to=read&from=3").unwrap();
        assert!(offers("unread") && !offers("read"));
        assert!(text(&get(&kindle, "")).contains("<small>Read"));
        post(&kindle, &format!("{faro}/mark"), "to=unread&from=3").unwrap();
        assert!(offers("read"));
        assert_eq!(kept::waiting(&kindle.config), 1);
    }

    #[test]
    fn a_kept_page_is_the_sites_page_with_strings_put_in_and_one_without_the_places_stays() {
        let dressed = |html: &str| {
            let extras = Dress {
                size: PLAIN_SIZE,
                query: String::new(),
                id: FARO.id.into(),
                v: VERSION.into(),
                mark: None,
                top: "[top]".into(),
                bottom: "[bottom]".into(),
            };
            dress(html.to_string(), &extras)
        };
        let html = FARO.html(4);
        let out = dressed(&html);
        assert!(out.contains("<body>[top]\n<nav>") && out.contains("</div>\n[bottom]</body>"), "{out}");
        assert_eq!(out.matches("<meta").count(), 2);
        let back = out
            .replace("[top]", "")
            .replace("[bottom]", "")
            .replace(&format!("?v={VERSION}&amp;s="), "?s=");
        assert_eq!(back, without_metas(&html).replace("<head>", &format!("<head>\n{METAS}")));
        let words = |html: &str| html.replace(['\n', ' '], "");
        let charset = "<metacharset=\"utf-8\">";
        let referrer = "<metaname=\"referrer\"content=\"no-referrer\">";
        assert_eq!(words(&without_metas(&html)), words(&html).replace(charset, "").replace(referrer, ""));
        assert_eq!(dressed("<body class='x'>t</body>"), "<body class='x'>[top]t[bottom]</body>");
        assert_eq!(dressed("just text"), "just text");
        assert_eq!(dressed("text <body"), "text <body");
    }

    #[test]
    fn no_tag_of_the_site_changes_where_a_kept_page_comes_from_or_leads_to() {
        for tag in [
            "<meta name=\"referrer\" content=\"unsafe-url\">",
            "<META NAME=referrer CONTENT=no-referrer>",
            "<meta\nname='&#114;eferrer' content='origin'/>",
            "<meta/http-equiv=refresh content='0;url=https://evil.example/'>",
            "<base href='https://evil.example/'>",
            "<bAsE\thref=//evil.example/>",
            "<me<meta>ta name=referrer content=no-referrer>",
            "<<meta>meta name=referrer content=no-referrer>",
            "<meta content='>' name=referrer>",
            "<meta name=referrer content=no-referrer",
        ] {
            let page = without_metas(&format!("<body><p>Before</p>{tag}")).to_ascii_lowercase();
            assert!(page.starts_with("<body><p>before</p>"), "{tag}: {page}");
            assert!(!page.contains("<meta") && !page.contains("<base"), "{tag}: {page}");
        }
        // Other names, and words about such a tag, stay as they are.
        let html = "<metadata>x</metadata><basefont><p>&lt;meta name=referrer&gt; meta base</p>";
        assert_eq!(without_metas(html), html);
    }

    #[test]
    fn a_comment_stays_with_the_section_of_the_version_it_was_written_in() {
        let kindle = Kindle::with("version", &[FARO]);
        pretend(Some(Network::Airplane));
        let comments = format!("{}/comments?v={VERSION}&s=4", at(&FARO));
        let field = |page: &str| {
            let (_, rest) = page.split_once("name='v' value='").expect("a version");
            rest.split_once('\'').unwrap().0.to_string()
        };
        assert_eq!(field(&text(&get(&kindle, &comments))), VERSION);
        // While she writes, the network comes and the document is a new one.
        kindle.site.offers(&[Paper { rev: "r2", ..FARO }]);
        kindle.restart();
        kindle.pass();
        kindle.site.seen();
        pretend(Some(Network::Airplane));
        let form = format!("{}/comment", at(&FARO));
        post(&kindle, &form, &format!("s=4&v={VERSION}&text=Yes")).unwrap();
        // The page behind her link was the old one too.
        assert_eq!(field(&text(&get(&kindle, &comments))), VERSION);
        // And one that says no version is on no section.
        post(&kindle, &form, "s=4&text=No").unwrap();
        kindle.pass();
        let seen = kindle.site.seen();
        assert_eq!(sent(&seen[0]).0, format!("POST {form} s=4&v={VERSION}&quote=&text=Yes"));
        assert_eq!(sent(&seen[1]).0, format!("POST {form} s=4&v=&quote=&text=No"));
    }

    #[test]
    fn a_kept_page_that_connects_looks_for_the_same_place_on_the_site_but_not_under_a_comment() {
        let kindle = Kindle::with("again", &[FARO]);
        let faro = at(&FARO);
        let again = |place: &Place| look_again(TOKEN, kindle.link(), place);
        let page = crate::swap::page(Response::kept(format!(
            "<body>{}</body>",
            again(&Place::page(&faro, 3))
        )));
        // The script does it: the browser would ask for a network.
        assert!(text(&page).contains(&format!(
            "<meta name='folio-again' content='10' data-to='/{TOKEN}/site/{}?at={faro}&amp;p=3'>",
            kindle.link().number
        )), "{}", text(&page));
        assert!(again(&Place::default()).contains(&format!("url=/{TOKEN}/site/{}'", kindle.link().number)));
        let comments = Place { tail: format!("{faro}/comments"), number: Some(("s", 2)), end: false };
        assert_eq!(again(&comments), "");
    }

    #[test]
    fn folios_header_on_a_kept_page_is_the_sites_and_touches_nothing_of_the_page() {
        let kindle = Kindle::with("header", &[FARO]);
        pretend(Some(Network::Disconnected));
        for tail in ["", "search", "k/books/d/0123456789ab", "k/books/d/0123456789ab/comments"] {
            let page = text(&get(&kindle, tail));
            let (_, body) = page.split_once("<body>").unwrap();
            let header = site_header(TOKEN, kindle.link()).replace("class='f", "class='fo-");
            assert!(body.starts_with(&format!("\n<style>{KEPT_CSS}</style>\n{header}")), "{tail}: {body}");
            // The site's rules name no such class, and ours nothing of its.
            for class in header.split("class='").skip(1) {
                assert!(class.starts_with("fo-"), "{class}");
            }
        }
        for rule in KEPT_CSS.lines().skip(1) {
            let (selectors, _) = rule.split_once('{').unwrap();
            assert!(selectors.split(',').all(|selector| selector.starts_with(".fo-")), "{rule}");
        }
        assert!(KEPT_CSS.starts_with("html{scroll-padding-top:"));
        // Handle, Close and the names look as they do on the site's page.
        let theirs = format!("{}{}", crate::home_page::FULL_CSS, include_str!("site.css"));
        let mut same = 0;
        for rule in theirs.lines().filter(|rule| {
            [".fg", ".fc", ".fb{", ".fn{"].iter().any(|start| rule.starts_with(start))
        }) {
            let ours = rule.replace(".f", ".fo-");
            assert!(KEPT_CSS.lines().any(|line| line == ours), "{ours}");
            same += 1;
        }
        assert_eq!(same, 11);
    }

    #[test]
    fn a_kindle_that_stands_still_keeps_nothing_and_leads_to_the_site() {
        let kindle = Kindle::with("paused", &[FARO]);
        pretend(Some(Network::Airplane));
        let halted = Visit { halted: true, ..visit(&kindle) };
        let path = ["k", "books", "d", FARO.id];
        assert_eq!(framed_at(&kindle, page(&halted, &path, "")), kindle.shelf().on_site(&at(&FARO)));
        let form = Form::parse(&turn(3)).unwrap();
        let answer = act(&halted, &["k", "books", "d", FARO.id, "turn"], &form).unwrap();
        assert!(text(&answer).contains("Folio is paused"));
        assert_eq!(kept::waiting(&kindle.config), 0);
    }

    #[test]
    fn the_secret_of_the_link_is_on_no_kept_page() {
        let kindle = Kindle::with("page-secret", &[FARO]);
        pretend(Some(Network::Airplane));
        let faro = at(&FARO);
        let mut answers = vec![
            post(&kindle, &format!("{faro}/turn"), &turn(3)).unwrap(),
            post(&kindle, &format!("{faro}/comment"), "text=Yes").unwrap(),
            post(&kindle, &format!("{faro}/comment"), "text=").unwrap(),
            get(&kindle, &faro),
        ];
        for tail in ["", "search", "k/books/d/0123456789ab/contents", "k/books/d/0123456789ab/comments"] {
            answers.push(get(&kindle, tail));
        }
        kindle.site.says("404 Not Found");
        kindle.restart();
        kindle.pass();
        pretend(Some(Network::Airplane));
        let start = get(&kindle, "");
        assert!(text(&start).contains("no longer valid"));
        answers.push(start);
        for answer in answers {
            let bytes = String::from_utf8(answer.to_bytes()).unwrap();
            assert!(!bytes.contains(SECRET) && !bytes.contains("127.0.0.1"), "{bytes}");
            assert!(!bytes.contains("<script"));
        }
    }
}
