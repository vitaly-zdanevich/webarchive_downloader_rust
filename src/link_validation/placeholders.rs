//! Narrow recognition of empty image slots in hidden, script-populated controls.

use cssparser::{Delimiter, Parser, ParserInput, parse_important};
use lol_html::html_content::Element;

use crate::html_attrs::decoded_attribute;

/// Inherited inline state. Visibility can be restored by a descendant, whereas
/// display:none or the HTML hidden attribute hides the entire subtree.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(super) struct Scope {
    suppressed: bool,
    invisible: bool,
    inert_link: bool,
}

impl Scope {
    /// Track only explicit declarations. A class name alone says nothing about
    /// visibility when the site's stylesheets may be absent.
    pub(super) fn inside(mut self, element: &Element<'_, '_>) -> Self {
        if element.tag_name() == "a" {
            self.inert_link =
                decoded_attribute(element, "href").is_some_and(|href| href.trim() == "#");
        }
        self.suppressed |= element.has_attribute("hidden");
        if let Some(style) = decoded_attribute(element, "style") {
            let mut input = ParserInput::new(&style);
            let mut parser = Parser::new(&mut input);
            let mut display = None;
            let mut visibility = None;
            while !parser.is_exhausted() {
                let parsed = parser.parse_until_before(Delimiter::Semicolon, |p| {
                    let name = p.expect_ident_cloned()?;
                    p.expect_colon()?;
                    let value = p.expect_ident_cloned()?;
                    let important = p.try_parse(parse_important).is_ok();
                    Ok::<_, cssparser::ParseError<'_, ()>>((name, value, important))
                });
                let _ = parser.expect_semicolon();
                if let Ok((name, value, important)) = parsed {
                    let (slot, hidden) = if name.eq_ignore_ascii_case("visibility") {
                        (&mut visibility, value.eq_ignore_ascii_case("hidden"))
                    } else if name.eq_ignore_ascii_case("display") {
                        (&mut display, value.eq_ignore_ascii_case("none"))
                    } else {
                        continue;
                    };
                    if important || !matches!(slot, Some((_, true))) {
                        *slot = Some((hidden, important));
                    }
                }
            }
            self.suppressed |= matches!(display, Some((true, _)));
            if let Some((hidden, _)) = visibility {
                self.invisible = hidden;
            }
        }
        self
    }

    /// A missing attribute or meaningful alternative text remains a defect.
    /// This check is only reached after ruling out a usable src or srcset.
    pub(super) fn is_empty_slot(self, image: &Element<'_, '_>) -> bool {
        self.inert_link
            && (self.suppressed || self.invisible)
            && ["src", "alt"].into_iter().all(|name| {
                decoded_attribute(image, name).is_some_and(|value| value.trim().is_empty())
            })
            && decoded_attribute(image, "title").is_none_or(|value| value.trim().is_empty())
    }
}
