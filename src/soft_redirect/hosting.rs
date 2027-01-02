//! Identify stock hosting pages returned with a successful HTTP status.

use std::cell::Cell;

use lol_html::html_content::TextType;
use lol_html::{HtmlRewriter, Settings, doc_text, element, text};

use super::normalized_prompt_text;

/// Check the page's own introduction. A product name can also occur in URLs,
/// styles, tutorials and error reports, so it only triggers HTML inspection.
pub(super) fn is_default_page(input: &str, lower: &str) -> bool {
    if !["ispmanager", "nginx", "apache", "hosting", "plesk", "iis"]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return false;
    }

    let mut title = String::new();
    let mut intro = String::new();
    let mut has_content_markup = false;
    let mut iis_title = None;
    let saw_code = Cell::new(false);
    let settings = Settings {
        element_content_handlers: vec![
            text!("title", |chunk| {
                if matches!(chunk.text_type(), TextType::RCData) {
                    title.push_str(chunk.as_str());
                }
                Ok(())
            }),
            element!("article, nav, template", |_| {
                has_content_markup = true;
                Ok(())
            }),
            // IIS welcome pages contain only a linked logo. Require the
            // corresponding title as well as the stock link and image.
            element!(
                "a[href*='go.microsoft.com/fwlink'] > img[src][alt]",
                |img| {
                    let src = img.get_attribute("src").unwrap_or_default();
                    iis_title = match (src.rsplit('/').next(), img.get_attribute("alt").as_deref())
                    {
                        (Some("welcome.png"), Some("IIS7")) => Some("iis7"),
                        (Some("iisstart.png"), Some("IIS")) => Some("iis windows server"),
                        _ => None,
                    };
                    Ok(())
                }
            ),
            // Debian's real default page includes a preformatted directory
            // tree. Only text before a code sample can establish a match.
            element!("pre, code", |_| {
                saw_code.set(true);
                Ok(())
            }),
        ],
        // Legacy documents can omit both head and body tags. Data excludes
        // the title, scripts, styles, comments and textarea examples.
        document_content_handlers: vec![doc_text!(|chunk| {
            if !saw_code.get() && matches!(chunk.text_type(), TextType::Data) {
                intro.push_str(chunk.as_str());
                if chunk.last_in_text_node() {
                    intro.push(' ');
                }
            }
            Ok(())
        })],
        ..Settings::default()
    };
    let mut parser = HtmlRewriter::new(settings, |_: &[u8]| {});
    if parser
        .write(input.as_bytes())
        .and_then(|_| parser.end())
        .is_err()
        || has_content_markup
    {
        return false;
    }
    let title = normalized_prompt_text(&title);
    if saw_code.get() && !title.starts_with("apache2 ") {
        return false;
    }
    if intro.trim().is_empty() {
        return iis_title == Some(title.as_str());
    }
    matches_template(&title, &normalized_prompt_text(&intro))
}

/// Match independent title and body signals. Keep generic personal homepages
/// such as "It works!" and "Coming soon" unless the stock message is present.
fn matches_template(title: &str, intro: &str) -> bool {
    match title {
        "" | "welcome!" | "welcome !" => is_ispmanager(intro),
        "welcome to nginx!" => is_nginx(intro),
        "test page for apache installation" => intro.starts_with(
            "if you can see this, it means that the installation of the apache web server software on this system was successful",
        ),
        "apache2 debian default page: it works" | "apache2 ubuntu default page: it works" => {
            let message = intro
                .strip_prefix("apache2 debian default page ")
                .or_else(|| intro.strip_prefix("apache2 ubuntu default page "))
                .or_else(|| intro.strip_prefix("apache2 default page "))
                .unwrap_or(intro);
            let message = message.strip_prefix("it works! ").unwrap_or(message);
            message.starts_with("this is the default welcome page used to test the correct operation of the apache2 server")
        }
        "apache http server test page" | "apache http server test page powered by centos" => {
            intro.starts_with("testing 123")
                && intro.contains(
                    "this page is used to test the proper operation of the apache http server",
                )
        }
        "default web site page" | "default website page" => intro.starts_with(
            "sorry! if you are the owner of this website, please contact your hosting provider",
        ),
        "domain default page" => {
            intro.starts_with("this is a default webpage generated for ")
                && intro.contains(" by plesk")
        }
        "web server's default page" => {
            intro.starts_with("web server's default page ")
                && intro.contains("there is no web site at this address")
                && intro.contains("plesk")
        }
        _ => false,
    }
}

/// Both the classic and newer nginx templates end with the same sign-off.
/// Allow just the installation notice as well, but preserve personal additions.
fn is_nginx(intro: &str) -> bool {
    let Some(message) = intro
        .strip_prefix("welcome to nginx! ")
        .unwrap_or(intro)
        .strip_prefix("if you see this page, ")
    else {
        return false;
    };
    let message = message
        .strip_prefix("the nginx web server ")
        .or_else(|| message.strip_prefix("nginx "));
    let Some(rest) =
        message.and_then(|text| text.strip_prefix("is successfully installed and working"))
    else {
        return false;
    };
    matches!(rest, "" | ". further configuration is required")
        || rest.ends_with("thank you for using nginx")
}

/// ISPmanager can omit the title and name a different host from the replay URL.
/// Require its complete creation notice and control-panel credit together.
fn is_ispmanager(intro: &str) -> bool {
    let notice = intro
        .strip_prefix("welcome ! ")
        .or_else(|| intro.strip_prefix("welcome! "))
        .unwrap_or(intro);
    let Some((host, credit)) = notice
        .strip_prefix("site ")
        .and_then(|rest| rest.split_once(" just created. real content coming soon. "))
    else {
        return false;
    };
    host.contains('.')
        && url::Host::parse(host).is_ok()
        && credit.trim_start_matches('©').trim_start() == "ispmanager control panel"
}

#[cfg(test)]
mod tests {
    use crate::soft_redirect::is_unusable_html_capture;

    const NOTICE: &str = "Site dev.example.org just created.<br><br>Real content coming soon.";
    const INSTALL: &str = "If you see this page, nginx is successfully installed and working.";

    /// A legacy control panel may use layout tables, no title and a linked footer.
    #[test]
    fn recognizes_untitled_ispmanager_page() {
        let html = format!(
            "<html><body><table><tr><td>Welcome !</td><td><b>{NOTICE}</b></td></tr></table>
            <a href='http://example.org'>&copy;&nbsp;ISPmanager control panel</a></body></html>"
        );
        assert!(is_unusable_html_capture(&html));
        assert!(is_unusable_html_capture(
            &html.replace("dev.example.org", "images.other.example")
        ));
    }

    /// The server name changed across nginx releases. Styles and inline links
    /// should not affect the visible installation message.
    #[test]
    fn recognizes_nginx_installation_pages() {
        for message in [
            INSTALL,
            "If you see this page, the nginx web server is successfully installed and\nworking.",
        ] {
            let html = format!(
                "<title>Welcome to nginx!</title><style>{}</style><h1>Welcome to nginx!</h1>
                <p>{message} Further configuration is required.</p>",
                "body {{ color: black; }}".repeat(100)
            );
            assert!(is_unusable_html_capture(&html));
            assert!(is_unusable_html_capture(&format!(
                "{html}<p>Visit <a>nginx.org</a>.</p><em>Thank you for using nginx.</em>"
            )));
        }
    }

    /// Distribution headings vary independently from the document title.
    #[test]
    fn recognizes_apache_distribution_default_pages() {
        assert!(is_unusable_html_capture(
            "<title>Test Page for Apache Installation</title><p>If you can see this, it means that
             the installation of the <a>Apache web server</a> software on this system was successful.</p>"
        ));
        for (os, heading) in [
            ("Debian", "Apache2 Debian Default Page"),
            ("Ubuntu", "Apache2 Ubuntu Default Page"),
            ("Ubuntu", "Apache2 Default Page"),
        ] {
            let html = format!(
                "<title>Apache2 {os} Default Page: It works</title><body>
                <span>{heading}</span><div>It works!</div><p>This is the default welcome page
                used to test the correct operation of the Apache2 server after installation on {os} systems.</p>
                <pre>/etc/apache2/</pre></body>"
            );
            assert!(is_unusable_html_capture(&html), "{heading}");
        }
        assert!(is_unusable_html_capture(
            "<title>Apache HTTP Server Test Page powered by CentOS</title><h1>Testing 123...</h1>
             This page is used to test the proper operation of the Apache HTTP server after it has been installed."
        ));
    }

    /// Some cPanel templates never mention the product by name.
    #[test]
    fn recognizes_control_panel_defaults_from_visible_messages() {
        for html in [
            "<title>Default Web Site Page</title><h1>SORRY!</h1>
             If you are the owner of this website, please contact your hosting provider: <a>webmaster@example.com</a>",
            "<title>Domain Default page</title><h1>This is a default webpage generated for
             <strong>example.org</strong> by <a>Plesk</a></h1>",
            "<title>Web Server&#39;s Default Page</title><h1>Web Server's Default Page</h1>
             This page is generated by Plesk. You see this page because there is no Web site at this address.",
        ] {
            assert!(is_unusable_html_capture(html), "{html}");
        }
    }

    /// Personal sites also use welcome.png. Only a stock image-only landing
    /// page with the matching Microsoft link and server title qualifies.
    #[test]
    fn requires_the_complete_iis_welcome_page() {
        for (title, src, alt) in [
            ("IIS7", "welcome.png", "IIS7"),
            ("IIS Windows Server", "iisstart.png", "IIS"),
        ] {
            let html = format!(
                "<title>{title}</title><body><a href='http://go.microsoft.com/fwlink/?linkid=66138'>
                 <img src='{src}' alt='{alt}'></a></body>"
            );
            assert!(is_unusable_html_capture(&html));
            for genuine in [
                html.replacen(title, "Photo album", 1),
                html.replace("go.microsoft.com", "example.com"),
                html.replace(src, "family.png"),
                html.replace("</body>", "<p>Welcome to my gallery!</p></body>"),
            ] {
                assert!(!is_unusable_html_capture(&genuine), "{genuine}");
            }
        }
    }

    /// A tutorial may reproduce the exact heading and installation message.
    #[test]
    fn preserves_articles_quotations_and_inert_examples() {
        for tag in [
            "article",
            "blockquote",
            "pre",
            "code",
            "template",
            "script",
            "style",
            "textarea",
        ] {
            let html = format!("<title>Welcome to nginx!</title><{tag}>{INSTALL}</{tag}>");
            assert!(!is_unusable_html_capture(&html), "{tag}");
        }
        for html in [
            format!("<title>Installing nginx</title><h1>Welcome to nginx!</h1>{INSTALL}"),
            format!("<title>Welcome to nginx!</title><!-- {INSTALL} --><img src='/nginx/1.jpg'>"),
            format!("<title>Welcome to nginx!</title>{INSTALL}<p>Here is how we migrated.</p>"),
            format!("<title>Welcome to nginx!</title>{INSTALL}<pre>server {{ ... }}</pre>"),
            format!("<div class='postbody'>{NOTICE} ISPmanager control panel</div>"),
            format!("<p>{NOTICE}</p><p>ISPmanager control panel</p><p>Read our launch notes.</p>"),
        ] {
            assert!(!is_unusable_html_capture(&html), "{html}");
        }
    }

    /// A short or unfinished site can still contain the author's own work.
    #[test]
    fn preserves_custom_homepages_and_incomplete_signals() {
        for html in [
            NOTICE,
            "<title>It works!</title><h1>It works!</h1>",
            "<title>Apache2 Debian Default Page: It works</title><body>My photos</body>",
            "<title>Welcome to nginx!</title><h1>Welcome to nginx!</h1>",
            "<title>Default Web Site Page</title>Contact your hosting provider.",
            "<title>Domain Default page</title><p>Our Plesk hosting guide</p>",
            "<p>Real content coming soon.</p><a>ISPmanager control panel</a>",
            "<p>Site my project just created. Real content coming soon. ISPmanager control panel</p>",
        ] {
            assert!(!is_unusable_html_capture(html), "{html}");
        }
    }
}
