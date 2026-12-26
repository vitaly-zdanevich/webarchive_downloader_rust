//! Identify actual network expressions in archived scripts. URL-looking prose, regular
//! expressions and navigation links are not automatically executed resource requests.
use super::*;
use oxc_ast::ast::{AssignmentExpression, AssignmentTarget, CallExpression};
use oxc_span::Span;

/// A request expression can be neutralized without deleting the rest of a legacy script.
struct Action {
    span: Span,
    url: Option<String>,
    disable: bool,
}

#[derive(Default)]
struct Requests(Vec<Action>);

/// Match only a complete hostname, including legacy scheme-relative addresses.
pub(crate) fn tracker_url(value: &str) -> bool {
    let value = value.trim();
    let url = if value.starts_with("//") {
        url::Url::parse(&format!("https:{value}"))
    } else {
        url::Url::parse(value)
    };
    url.is_ok_and(|url| {
        url.host_str()
            .is_some_and(crate::noise::is_external_tracker_or_ad_host)
    })
}

/// Literal left prefix of a concatenation, without guessing the computed suffix.
fn prefix<'a>(expr: &'a Expression<'_>) -> Option<(&'a str, bool)> {
    match expr.without_parentheses() {
        Expression::StringLiteral(value) => Some((value.value.as_str(), false)),
        Expression::BinaryExpression(binary) if binary.operator.as_str() == "+" => {
            prefix(&binary.left).map(|(value, _)| (value, true))
        }
        Expression::TemplateLiteral(template) => Some((
            template.quasis.first()?.value.cooked.as_ref()?.as_str(),
            !template.expressions.is_empty(),
        )),
        _ => None,
    }
}

impl Requests {
    /// Flag computed root paths separately from static URLs so validation never
    /// treats a partial URL as an asset to fetch.
    fn resource(&mut self, span: Span, value: &Expression<'_>) {
        let Some((url, dynamic)) = prefix(value) else {
            return;
        };
        let url = url.trim();
        let root = url.starts_with('/') && !url.starts_with("//");
        let external =
            url.starts_with("//") || url.starts_with("https://") || url.starts_with("http://");
        if !(dynamic && root || external) {
            return;
        }
        self.0.push(Action {
            span,
            url: Some(url.to_owned()),
            disable: tracker_url(url) || (dynamic && root && url.contains('?')),
        });
    }

    /// Recognize analytics APIs and script-tag loaders by their call sites.
    fn analytics(&mut self, span: Span) {
        self.0.push(Action {
            span,
            url: None,
            disable: true,
        });
    }
}

impl<'a> Visit<'a> for Requests {
    fn visit_assignment_expression(&mut self, node: &AssignmentExpression<'a>) {
        let property = match &node.left {
            AssignmentTarget::StaticMemberExpression(m) => Some(m.property.name.as_str()),
            AssignmentTarget::ComputedMemberExpression(m) => {
                m.static_property_name().map(|s| s.as_str())
            }
            _ => None,
        };
        if matches!(property, Some("src" | "poster" | "srcset")) {
            self.resource(node.span, &node.right);
        }
        walk::walk_assignment_expression(self, node);
    }

    fn visit_call_expression(&mut self, node: &CallExpression<'a>) {
        let arg = |n: usize| node.arguments.get(n).and_then(Argument::as_expression);
        let (receiver, method) = match &node.callee {
            Expression::Identifier(id) => ("", id.name.as_str()),
            Expression::StaticMemberExpression(member) => {
                let receiver = match &member.object {
                    Expression::Identifier(id) => id.name.as_str(),
                    _ => "?",
                };
                (receiver, member.property.name.as_str())
            }
            _ => ("?", ""),
        };
        match (receiver, method) {
            // Short identifiers also occur in minified application code.
            ("" | "window", "ga" | "gtag" | "fbq" | "ym")
                if matches!(arg(usize::from(method == "ym")), Some(Expression::StringLiteral(k))
                    if matches!(k.value.as_str().rsplit('.').next().unwrap_or_default(),
                        "create" | "send" | "require" | "set" | "provide" | "config" | "js" | "event" |
                        "consent" | "init" | "hit" | "reachGoal" | "track" | "trackCustom")) => self.analytics(node.span),
            // Analytics.js commonly passes its script URL into an anonymous loader.
            ("?", "") if matches!(node.callee.without_parentheses(), Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_))
                && node.arguments.iter().any(|arg| matches!(arg, Argument::StringLiteral(s) if tracker_url(s.value.as_str()))) => self.analytics(node.span),
            ("_gat", "_getTracker" | "_createTracker") |
            ("_gaq" | "_paq", "push") |
            ("pageTracker", "_trackPageview" | "_trackEvent" | "_initData") => self.analytics(node.span),
            ("document", "write" | "writeln") => {
                // Older GA loaders use unescape("%3Cscript ...") and compute the scheme.
                let mut detector = TrackerLiteral(false);
                detector.visit_arguments(&node.arguments);
                if detector.0 { self.analytics(node.span); }
            }
            (_, "setAttribute") if matches!(arg(0), Some(Expression::StringLiteral(k)) if k.value == "src") => {
                if let Some(v) = arg(1) { self.resource(node.span, v); }
            }
            (_, "open") if matches!(arg(0), Some(Expression::StringLiteral(k)) if matches!(k.value.as_str(), "GET" | "POST" | "HEAD")) => {
                if let Some(v) = arg(1) { self.resource(node.span, v); }
            }
            ("navigator", "sendBeacon") | ("window" | "", "fetch") => {
                if let Some(v) = arg(0) { self.resource(node.span, v); }
            }
            _ => {}
        }
        walk::walk_call_expression(self, node);
    }
}

/// Inspect literal URL fragments only inside a document.write call.
struct TrackerLiteral(bool);

impl<'a> Visit<'a> for TrackerLiteral {
    fn visit_string_literal(&mut self, literal: &StringLiteral<'a>) {
        self.0 |= literal
            .value
            .split(['\'', '"', ' ', '=', '<', '>'])
            .any(|token| {
                tracker_url(token)
                    || token
                        .split_once('/')
                        .is_some_and(|(host, _)| crate::noise::is_external_tracker_or_ad_host(host))
            });
    }
}

/// Parse as a program or event-handler body. Leave ambiguous source untouched.
fn actions(source: &str) -> Vec<Action> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::unambiguous())
        .with_options(ParseOptions {
            allow_return_outside_function: true,
            ..ParseOptions::default()
        })
        .parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return vec![];
    }
    let mut requests = Requests::default();
    requests.visit_program(&parsed.program);
    requests.0
}

/// Report network prefixes without making discovery crawl incomplete URLs.
pub(crate) fn prefixes(source: &str) -> impl Iterator<Item = String> {
    actions(source).into_iter().filter_map(|action| action.url)
}

/// Replace only offending expressions. Parentheses preserve precedence in larger expressions.
pub(crate) fn clean(source: &str) -> String {
    let mut edits = actions(source);
    edits.retain(|a| a.disable);
    edits.sort_by_key(|a| (a.span.start, std::cmp::Reverse(a.span.end)));
    let mut output = String::new();
    let mut end = 0;
    for action in edits {
        let start = action.span.start as usize;
        if start < end {
            continue;
        }
        output.push_str(&source[end..start]);
        output.push_str("(void 0)");
        end = action.span.end as usize;
    }
    output.push_str(&source[end..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dynamic image requests to a server must not disable gallery keyboard logic.
    #[test]
    fn removes_computed_ping_and_tracker_in_mixed_script() {
        let js = r#"function ping(){img.src="/ajax/service/ping?t="+Date.now(); next();}
            window.onkeydown = next; new Image().src = "//counter.yadro.ru/hit?r" + location.href;
            navigate('article.html');"#;
        let out = clean(js);
        assert!(!out.contains("/ajax/") && !out.contains("counter.yadro"));
        assert!(
            out.contains("next();")
                && out.contains("onkeydown = next")
                && out.contains("article.html")
        );
        assert_eq!(out, clean(&out));
        assert_eq!(
            prefixes(js).collect::<Vec<_>>(),
            ["/ajax/service/ping?t=", "//counter.yadro.ru/hit?r"]
        );
    }

    /// A legacy library loader and its analytics calls should disappear together.
    #[test]
    fn removes_analytics_loader_and_commands() {
        let js = "(function(w,s,u){s.src=u;})(window,script,'https://www.google-analytics.com/analytics.js'); window.ga('create', 'UA-1'); ga('send','pageview'); gallery();";
        assert_eq!(clean(js), "(void 0); (void 0); (void 0); gallery();");
    }

    /// A URL example, similar hostname, relative dynamic gallery and ordinary outgoing link are inert.
    #[test]
    fn preserves_prose_navigation_and_local_images() {
        let js = r#"/*ga('send');*/ const quote = "counter.yadro.ru";
            ga(x); ym(y); ga('gallery', n); el.src = 'photos/' + n + '.jpg'; location.href = '/article?q=' + id;
            el.src = 'https://notgoogle-analytics.com/example.jpg';"#;
        assert_eq!(clean(js), js);
        assert_eq!(prefixes(js).count(), 1);
    }
}
