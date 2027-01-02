# webarchive-downloader-rust

[![Quality Gate Status](https://sonarcloud.io/api/project_badges/measure?project=vitaly-zdanevich_webarchive_downloader_rust&metric=alert_status)](https://sonarcloud.io/summary/new_code?id=vitaly-zdanevich_webarchive_downloader_rust)
[![Coverage](https://sonarcloud.io/api/project_badges/measure?project=vitaly-zdanevich_webarchive_downloader_rust&metric=coverage)](https://sonarcloud.io/summary/new_code?id=vitaly-zdanevich_webarchive_downloader_rust)
[![Bugs](https://sonarcloud.io/api/project_badges/measure?project=vitaly-zdanevich_webarchive_downloader_rust&metric=bugs)](https://sonarcloud.io/summary/new_code?id=vitaly-zdanevich_webarchive_downloader_rust)
[![Vulnerabilities](https://sonarcloud.io/api/project_badges/measure?project=vitaly-zdanevich_webarchive_downloader_rust&metric=vulnerabilities)](https://sonarcloud.io/summary/new_code?id=vitaly-zdanevich_webarchive_downloader_rust)
[![Code Smells](https://sonarcloud.io/api/project_badges/measure?project=vitaly-zdanevich_webarchive_downloader_rust&metric=code_smells)](https://sonarcloud.io/summary/new_code?id=vitaly-zdanevich_webarchive_downloader_rust)
[![Duplicated Lines](https://sonarcloud.io/api/project_badges/measure?project=vitaly-zdanevich_webarchive_downloader_rust&metric=duplicated_lines_density)](https://sonarcloud.io/summary/new_code?id=vitaly-zdanevich_webarchive_downloader_rust)
[![Maintainability](https://sonarcloud.io/api/project_badges/measure?project=vitaly-zdanevich_webarchive_downloader_rust&metric=sqale_rating)](https://sonarcloud.io/summary/new_code?id=vitaly-zdanevich_webarchive_downloader_rust)
[![Reliability](https://sonarcloud.io/api/project_badges/measure?project=vitaly-zdanevich_webarchive_downloader_rust&metric=reliability_rating)](https://sonarcloud.io/summary/new_code?id=vitaly-zdanevich_webarchive_downloader_rust)
[![Security](https://sonarcloud.io/api/project_badges/measure?project=vitaly-zdanevich_webarchive_downloader_rust&metric=security_rating)](https://sonarcloud.io/summary/new_code?id=vitaly-zdanevich_webarchive_downloader_rust)
[![Lines of Code](https://sonarcloud.io/api/project_badges/measure?project=vitaly-zdanevich_webarchive_downloader_rust&metric=ncloc)](https://sonarcloud.io/summary/new_code?id=vitaly-zdanevich_webarchive_downloader_rust)
[![Technical Debt](https://sonarcloud.io/api/project_badges/measure?project=vitaly-zdanevich_webarchive_downloader_rust&metric=sqale_index)](https://sonarcloud.io/summary/new_code?id=vitaly-zdanevich_webarchive_downloader_rust)

Download a static copy of a website from the Internet Archive Wayback Machine.

The Cargo package and executable use kebab-case:

```sh
webarchive-downloader-rust another.by
```

Inside Rust code, Cargo exposes the library crate as `webarchive_downloader_rust` because Rust identifiers cannot contain hyphens. That split is normal Rust practice.

## Status

This is an early but working Rust CLI. It:

- queries the Wayback CDX API for archived captures, paginating automatically with `showResumeKey`/`resumeKey` so large domains are not truncated at one CDX page
- keeps the latest capture per original URL by default
- downloads files sequentially to keep memory use low and avoid hammering the Internet Archive
- retries transient Wayback CDX failures indefinitely with backoff and diagnostic retry logs
- logs each capture timestamp, URL, and destination before downloading it
- resumes from saved HTML and CSS, updating their links when a referenced capture becomes available locally
- writes through temporary files and renames atomically after success
- handles Ctrl-C by stopping new downloads and reporting the partial output
- reports the output folder size and 10 biggest files at the end
- prints elapsed runtime followed by the finish date and time in the machine's local timezone
- tries alternate captures for recognized HTML redirects, verification screens, hosting defaults and server errors, including ones served with HTTP 200
- skips duplicate session-only URLs and known hosting placeholder paths by default
- streams binary files to disk
- verifies newly fetched replay bytes against Wayback's indexed SHA-1 when available and retries other captures on a mismatch
- replaces eligible JPEGs with smaller JPEG XL files after verifying byte-exact reconstruction (disable with `--no-jpeg-xl`)
- recursively discovers linked pages and resources on related hosts, including pages omitted from the initial CDX result and linked URLs that were only archived as HTTP 3xx redirects to related-host 200 captures
- rewrites common HTML and CSS links to local relative paths
- inserts a non-visible HTML comment at the top of rewritten HTML pages with the Wayback Machine snapshot URL (disable with `--no-wayback-comment`)
- can repair an existing output directory by fetching missing static assets that are present in Wayback
- queries Wayback directly for missing local static assets that were not present in the initial CDX result
- creates conservative local aliases for obvious static asset filename variants, such as `screen4.jpg` to an archived `screenshot4.jpg`
- creates topic aliases only after exact Wayback recovery and only within the destination forum directory using structural identity (post anchors, topic/post query hashes, or same-row post-anchor corroboration); bare titles never establish topic identity and shared post IDs never cross subdomains or separate forums
- fixes links to phpBB posts after topic aliases are saved. For example, a link to `#20827` becomes `#p20827` when the destination contains only the latter spelling
- retains unresolved links and resource references instead of hiding gaps in the local mirror
- validates generated local links after download and reports missing files
- writes to `public/` by default, which matches GitLab Pages conventions

## Install

From this repository:

```sh
cargo install --path .
```

Or run without installing:

```sh
cargo run --release -- another.by
```

## Usage

Download a domain, including its archived subdomains, into `public/`:

```sh
webarchive-downloader-rust another.by
```

Narrow the initial CDX search to one host when a domain-wide inventory is not
needed (linked discovery can still follow references to related subdomains):

```sh
webarchive-downloader-rust another.by --match-type host
```

Choose an output directory. To resume an interrupted download, run the same command again:

```sh
webarchive-downloader-rust another.by --output public
```

Resume reuses existing non-empty files. With rewriting and linked discovery
enabled, it reads saved HTML, CSS, and recorded references to find missing
content. If it recovers an image from another host, for example, it updates the
image URL in the saved page or stylesheet to point to the local file. This works
on saved UTF-8 documents even if their Wayback replay has disappeared. A raw
HTML page with its own `<base href>` needs a full rewrite before a browser can
resolve links relative to the saved page.
New downloads are written through temporary files before being renamed into
place. If Wayback's CDX index
points at a snapshot that now returns a permanent missing status such as 404,
the downloader tries other indexed captures before reporting the file as
unavailable.

### Verification during a download

Each fresh transfer checks the SHA-1 recorded for that capture in the CDX index,
when present. The check covers binary files and the original bytes of pages,
stylesheets, and scripts before rewriting. Large files are hashed as they stream
to disk. When the archived HTTP headers give a comparable original body length,
the downloader also checks the byte count. For gzip, Brotli and HTTP deflate
replays, the downloader checks both the encoded and decoded bytes. The digest
and comparable origin length must agree on the same representation. The
published file contains the decoded bytes that a static host can serve.
The CDX length describes the archive
record and can differ from the download size. [Internet Archive CDX writer](https://github.com/internetarchive/CDX-Writer/blob/master/cdx_writer.py)

For an `.exe`, the downloader checks the DOS header and declared image length.
For PE32 and PE32+ it also checks the Windows headers and section bounds.
For a `.zip`, it checks the directory and member bounds, then reads unencrypted
stored and deflated members to verify their CRCs. Encrypted entries and other
compression methods receive the structural checks the ZIP reader supports.
These checks run on the temporary file without launching a program or extracting
files. They also apply when the archive has no usable digest. For other formats
with no digest, successful transfer alone provides no independent content check.

A mismatch, malformed file, or partial HTTP replay triggers another indexed
capture within `--from` and `--to`, following `--strategy`. Another date can
work even if it has the same indexed digest. If all eligible captures fail
verification, the CLI reports the failure, exits with status 1, and leaves the
rejected bytes out of the published site. A digest mismatch can arise from
damaged bytes or from Wayback serving a different encoding of the indexed
content. Verification runs automatically during a fresh download.

The completion footer includes the calculated weekday:

```text
elapsed time: 8h 28m 59s
Finished at 2026 September 11, Friday, 23:59
```

Inspect selected captures without downloading:

```sh
webarchive-downloader-rust another.by --list --limit 20
```

Validate an existing output directory without downloading or modifying files:

```sh
webarchive-downloader-rust --validate-only --output public --strict-validate-links
```

Fix navigation links to HTML files already downloaded, without contacting Wayback:

```sh
webarchive-downloader-rust --repair-local-links --output public --strict-validate-links
```

This explicitly modifies existing HTML files, so keep a backup first. It repairs
local anchor/area links such as `faq.php?sid=...` only when `faq.php.html` exists
and is nonempty. It preserves fragments and unrelated bytes, skips meaningful
queries, forms, external links and pages with a `<base>` URL, and never creates
placeholder content. Repeating the repair makes no further changes. Remaining
missing links still produce exit code 2 with `--strict-validate-links`.

Repair an existing output directory. This fetches only recoverable missing static
assets from Wayback, then reports assets that are not archived or exceed the size
cap:

```sh
webarchive-downloader-rust another.by --repair-output --output public
```

Download an older museum snapshot:

```sh
webarchive-downloader-rust another.by --to 20141231 --strategy latest
```

Force a full refresh of already downloaded files:

```sh
webarchive-downloader-rust another.by --overwrite
```

Even with `--overwrite`, a recognized HTML error/redirect cannot replace an
existing nonempty file. Failed transfers also leave the existing file intact.

### Public static hosting

Fresh downloads prepare the site for public viewing by default. The downloader
localizes recoverable resources first. It then removes recognized tracker embeds,
live frames and external scripts that still point off-site. It neutralizes known
analytics calls and computed root requests such as a timer assigning
`img.src = "/ajax/ping?t=" + Date.now()`. Local gallery scripts, structured data
and ordinary outgoing links remain available.

If a full-size photo is missing, the public copy can show a labelled archived
thumbnail. The thumbnail must link directly to the detail page, match the
missing filename and come from a `thumb/`, `thumbs/`, `thumbnail/` or
`thumbnails/` subdirectory of the same image directory. Conflicting previews
and existing responsive images are skipped. The downloader adds a
[`srcset` candidate](https://developer.mozilla.org/en-US/docs/Web/HTML/Reference/Elements/img#srcset)
and retains the original `src`. Strict validation still reports the missing
photo. A resumed public build removes the preview when it recovers the original.

When the **detail page itself is missing**, the downloader checks whether the
album name and photo filename in the page and thumbnail paths agree. For
example, `trip/lake/index.html` and `media/trip/thumbs/lake.jpg` identify the
same album and photo. Only a simple link around one image qualifies. Conflicting
matches, links with captions or click handlers, and responsive images are skipped.

- If the full-size photo survives, the thumbnail opens that file directly.
  If the thumbnail is missing too, the browser uses the full-size photo in its place.
- If only the thumbnail survives, it stays visible without a link. Its tooltip
  explains that the original photograph is unavailable in this archive.

The original local destination stays in `data-wayback-detail-href` for validation
and recovery. The missing page still counts in strict validation. A resumed build
restores its link when the page becomes available.

Newly rewritten HTML includes a [Content Security Policy](https://developer.mozilla.org/en-US/docs/Web/HTTP/Guides/CSP)
that restricts automatic resource loads to local sources and blocks form submissions.
External references can still appear in the validation report, including remote
images blocked by that policy. Archived JavaScript can still run and navigate,
and pages on the same origin share access to that origin. Publish on a dedicated
origin and review the site before sharing it. The policy cannot make arbitrary
archived code trustworthy.

Use `--no-museum` to skip thumbnail previews and gallery link changes while
keeping the original live behavior alongside local link rewriting.
Use `--no-rewrite` to keep the captured response
bytes. Use a fresh output directory when changing these choices. Skipped pages
keep their previous presentation.

```sh
webarchive-downloader-rust example.org --output public \
    --capture-cache ../wayback-captures
```

- `--capture-cache DIR` stores verified, complete Wayback responses in a private
  directory outside the publication tree. Reuse that directory across fresh
  downloads. The key includes the archive replay URL, exact original URL,
  timestamp and indexed digest. The downloader checks stored bytes and passes
  each hit through normal decoding, validation and rewriting. Damaged entries
  are fetched again. Captures without a usable CDX digest and partial responses
  are excluded. Discovery still requires Wayback and the cache cannot supply
  records missing from the current index.
- Rewritten downloads generate `unreachable.html` by default, including
  on resume. Link to it from your project description or archive landing page.
  The historical homepage stays unchanged by the index generator. The index lists
  pages outside local navigation from the homepage with escaped titles and
  relative links. The scan follows anchors, image maps, frames and refresh
  targets. It does not run scripts. The index skips recognized errors,
  generated redirects, common private paths, password forms and pages marked
  `noindex`. Review the list before publication. These exclusions apply to the
  index only. A captured file already using the index name is preserved.
  `--no-index-unreachable` skips generation and leaves any existing index alone.
  `--no-rewrite` also skips generation. `--no-museum` leaves index generation enabled.
- Directory URLs with a known non-HTML type keep the matching extension.
  For example, a captured RSS feed at `/rss/` becomes `rss/index.xml` and
  incoming links point to that file.

### Reversible JPEG XL images

Rewritten downloads use [JPXL](https://github.com/liminalism/JPXL) by default.
The codec is built into the downloader. For each eligible JPEG, the downloader
compares the complete JPEG XL file size with the original size. It keeps the
JPEG on a tie or an increase. A smaller file must reconstruct the original
JPEG byte for byte, including its metadata, before it can replace the JPEG.
There is no second lossy compression step.

For example, `photos/pic.jpg` becomes `photos/pic.jpg.jxl`. The downloader
updates recognized local HTML, CSS and JavaScript references before removing
the original. It keeps the JPEG if a recognized link still uses it. The
download report counts the images replaced and the bytes saved in those images.
The private `.wayback-state/jpeg-xl.json` file records hashes for resuming.
The optional capture cache always retains original replay data.

Visitors need [JPEG XL browser support](https://caniuse.com/jpegxl) for
converted images. To keep JPEGs, use a fresh output directory and run

```sh
webarchive-downloader-rust example.com --no-jpeg-xl --output public-jpeg
```

`--no-rewrite` also keeps the original files. The downloader skips unsupported
JPEGs, occupied output names, files over 64 MiB and images over 33,554,432
pixels. It keeps extensions used in common computed gallery URLs such as
`id + '.jpg'`. Arbitrary runtime paths can still escape detection, so test
interactive galleries before publishing.

To recover a JPEG independently with [libjxl](https://github.com/libjxl/libjxl),
run `djxl photos/pic.jpg.jxl recovered.jpg`.

### Maximum Content Recovery

To include indexed subdomains and recursively follow archived links without a
file-size cap or date limit, use:

```sh
webarchive-downloader-rust smallrockets.com --recover-existing \
	--output /tmp/smallrockets-preservation
```

No extra flag is needed to include indexed subdomains, enable linked discovery,
or allow unlimited file sizes.
Do not pass `--limit`, `--no-rewrite`, or `--max-extra-download-size-mib 0` for
this mode. Add `--ssh USER@HOST` only for a working, trusted SSH route. A normal
run against an existing output directory reuses local pages and saved original
references, and updates links to recovered files. `--recover-existing` additionally retries
recognizable local HTML error pages and replaces them only after a usable
capture is found. Back up the output first and keep using the same directory;
do not delete it between recovery attempts. `--repair-output` alone only
recovers static assets.

Captures and replay failures are recorded in `.wayback-state/captures.jsonl`
inside the output directory. The append-only journal preserves original URLs,
capture timestamps, raw outgoing references, and failure reasons. Local alias
substitutions (topic, directory-index, and static-asset aliases) are recorded
separately in `.wayback-state/aliases.jsonl` with target path, source path,
matching rule, and referring page so every non-exact file remains auditable.
Keep `.wayback-state/` privately alongside the archive. Exclude it from the public
deployment because it includes original references and script sources. Local
query hashes cannot reconstruct the original URLs. Use the separate capture
cache to retain verified response bodies.
Original references are retained even when linked downloads are disabled.
Successful streamed downloads also record the original URL, timestamp, and CDX
digest of the capture that supplied the published file, including a fallback.

After static recovery and alias creation, `.wayback-state/missing-assets.jsonl`
lists unresolved local asset paths, candidate URLs and the outcome of the last
recovery pass. A new pass replaces the report and clears resolved entries.
An empty CDX result (`no_matching_capture`) only describes the search within
the chosen scope. A failed search (`lookup_failed`) is inconclusive. Other
outcomes include an unknown original URL, a size limit, an unavailable replay
with its HTTP status, or failed payload verification. Keep this report private.

Resume uses local references and the journal without replaying healthy files.
An interrupted final journal entry is ignored with a warning; earlier
successful entries remain usable.

Static recovery looks up versioned assets using the original URLs in the journal.
It skips guesses based on generated query hashes or script filenames. When no
exact capture exists for a CSS URL with only a numeric version such as
`?v=12`, `?ver=3.2b` or `?version=4`, the downloader can copy a saved stylesheet
at the same host and path. It requires at least two distinct saved variants,
matching published bytes and no conflicting CDX digests. The primary host and
its www spelling share a namespace. Other hosts remain separate. The alias
journal identifies these substitutions as `static_asset_identical_css_versions`.
The saved variants provide evidence for a fallback. They cannot prove what the
missing version contained.

Exact CDX responses are reused across recovery passes within one run. A long
crawl can recheck empty lookups for external assets and local or related-host images.
Empty results expire between runs, and CDX failures are never cached as
missing content. Forum error detection uses structured message containers and
does not treat quotations inside discussions as missing-content pages. Missing
directory-index links can reuse a usable sibling `index.htm`, without replacing
existing files or inventing page content. Recovery remains limited to content
that Wayback can actually return; the tool cannot recreate unarchived posts.
Recovery stays within related hosts and the requested date range, fetches from
Wayback rather than live sites, and stops following cycles already visited in
the current run. Domain-wide discovery can take longer than an explicit
host-scoped run.

This is not a complete historical backup of every capture: one selected version
per mapped URL is saved. Content never captured by Wayback, inaccessible
captures, and dependencies generated only by executing scripts can remain missing.

## GitHub Actions archiver

This repository includes a manual `Archive website` GitHub Actions workflow for
small sites. Open the Actions tab, choose `Archive website`, click `Run workflow`,
and provide a domain or URL. The workflow builds the downloader, writes the site
to `public/`, packs `website-archive.tar.gz`, and stores it as a downloadable
artifact for 7 days. Its `match_type` input defaults to `domain`, matching the CLI.

For repeated runs, set the `ARCHIVE_TARGET` repository variable and leave the
manual `target` input empty. Optional variables and secrets:

- `ARCHIVE_TARGET`: default domain or URL to archive.
- `WAYBACK_SSH_DESTINATION`: default SSH fallback destination or destinations,
  such as `ubuntu@151.145.94.114`. Use commas, spaces, or newlines to provide
  multiple fallbacks.
- `WAYBACK_SSH_PRIVATE_KEY`: private key secret used when SSH fallback is
  configured.

GitHub-hosted runners can run one job for up to 6 hours, so this workflow is
intended for modest sites, not multi-day domain downloads. Use a self-hosted
runner or a VPS for larger preservation runs.

During a long run, press Ctrl-C once to stop after current requests finish. Already
completed files stay in place, incomplete temporary files are not promoted, and the
final report still prints the output size and biggest files. Press Ctrl-C a second
time to exit immediately.

Useful options:

```text
--match-type domain|host|prefix|exact
--strategy latest|earliest
--from YYYYMMDDhhmmss
--to YYYYMMDDhhmmss
--limit N
--validate-only
--repair-local-links
--repair-output
--overwrite
--recover-existing
--no-rewrite
--no-museum
--no-jpeg-xl
--capture-cache DIR
--no-index-unreachable
--no-wayback-comment
--no-validate-links
--strict-validate-links
--max-extra-download-size-mib N
--timeout-seconds N
--ssh USER@HOST  (repeatable)
--user-agent "webarchive-downloader-rust/0.11.0 your-email@example.com"
```

## GitHub Pages

Downloads (including resumed runs), `--repair-output`, and `--repair-local-links`
create an empty `.nojekyll` file in the output directory when it is absent.
Keep this file at the root of your GitHub Pages publishing source: it disables
Jekyll processing so archived paths such as `_hosts/` are published.
Existing marker files are preserved. `--list` and `--validate-only` remain
read-only and do not create the marker.

See GitHub's [static site publishing instructions](https://docs.github.com/en/pages/getting-started-with-github-pages/creating-a-github-pages-site)
and [Jekyll file exclusions](https://docs.github.com/en/pages/setting-up-a-github-pages-site-with-jekyll/about-github-pages-and-jekyll).

## GitLab Pages

For a museum repository, commit the downloaded `public/` directory and add a Pages job like this:

```yaml
pages:
  stage: deploy
  script:
    - test -d public
  artifacts:
    paths:
      - public
  only:
    - main
```

Then run:

```sh
webarchive-downloader-rust another.by --output public
```

Review the result locally, commit `public/`, and push to GitLab.

## Notes

The default `--match-type domain` asks the CDX API for the target and its
subdomains to maximize content discovery, including pages not linked from the
primary site. Subdomains are written under `_hosts/<hostname>/` so their paths
cannot collide with the primary site. Use `--match-type host` to narrow the
initial CDX search to one host.

Even with `--match-type host`, the downloader follows linked pages and resources
on related hosts. Each recovered HTML/CSS document contributes another wave of
references, including extensionless pages, `srcset` images, CSS `@import` rules,
and nested stylesheet resources. Protocol-relative URLs and Wayback-wrapped
URLs retain their original queries. With `--match-type host`, only referenced
subdomain URLs are queried; that mode skips the domain-wide CDX inventory but
does not prohibit related-host downloads.
Extra subdomain files are stored under
`_hosts/<hostname>/`. By default there is no size cap for preservation
completeness. Use `--max-extra-download-size-mib N` to cap each extra download
at `N` MiB, or `--max-extra-download-size-mib 0` to disable this pass.
CDX records that omit their archived length are still attempted; an explicit
size cap is checked against the response bytes before saving the file; binary
downloads are stopped during streaming when they exceed the cap.

Primary CDX discovery, extra linked files, and static asset recovery all retry
patiently because preservation completeness matters more than short run time.
If Wayback starts returning 429s, 5xx responses, timeouts, or TCP-level
connection failures, the downloader backs off with a shared cooldown and keeps
waiting. CDX requests begin five seconds apart. Each 429 doubles that minimum
spacing up to five minutes, while sustained successful requests gradually reduce
it again.

The downloader uses Wayback `id_` snapshot URLs so it gets archived bytes with minimal Wayback rewriting, then performs local HTML/CSS rewrites itself. The rewrite pass handles ordinary links and resources, `srcset`, inline CSS, common JavaScript URL strings, old image rollover handlers, dropdown `option` values that contain URLs, meta-refresh targets, and legacy applet/object/param resource attributes. Rewritten HTML pages also receive a non-visible `<!-- Archived from Wayback Machine: ... -->` comment at the top (after any leading XML declaration or `<!DOCTYPE ...>`), linking directly to the saved capture on Wayback Machine; pass `--no-wayback-comment` to omit it, or `--no-rewrite` to keep original archived bytes completely untouched.

Before rewriting HTML/CSS, the downloader decodes text with
[`encoding_rs`](https://docs.rs/encoding_rs/). Encoding selection checks byte-order
marks, the original HTTP `Content-Type` (or replay header when unavailable), and
HTML charset metadata in the first 1,024 bytes or a leading CSS `@charset` rule.
Without a recognized declaration, valid UTF-8 is retained; other bytes use the
Windows-1252 fallback common to older Western websites. Other legacy encodings
need a correct declaration; the downloader does not guess the language.
Rewritten charset declarations identify UTF-8, and non-ASCII output gets a UTF-8
byte-order mark so local browsers can decode even pages without charset metadata.
Malformed declared text is reported as a failed download instead of silently
saving replacement characters. `--no-rewrite` keeps the selected response bytes
unchanged, including their original encoding. Inline scripts and styles retain
raw operators, markup strings, and comment delimiters while URLs are rewritten.

HTML attribute character references (`&amp;`, `&#38;`, and `&#x26;`, for example)
are decoded once before discovering or rewriting URLs. Rewritten attribute values
are escaped for HTML again. CSS and JavaScript raw text keep literal entity-like
text; generated HTML strings are decoded only when their HTML is parsed.

JavaScript string handling uses the [Oxc parser](https://docs.rs/oxc_parser/).
It decodes escapes before rewriting URLs or embedded HTML, then escapes edited
values for their original quotes. Discovery and validation use the same decoded
strings, including event handlers, so generated static dependencies can be
downloaded too. Comments, regular expressions, template text, non-JavaScript
data blocks, invalid scripts, and strings with lone UTF-16 surrogates are not
rewritten. This is static analysis, not JavaScript execution.
String operands of `+` concatenations are not treated as complete URLs: rewriting
a directory prefix or markup suffix in isolation would change the generated URL.
Complete HTML fragments and independent URL arguments inside those expressions
are still processed. Runtime-generated URLs are otherwise left unchanged, so
static analysis cannot guarantee that every dynamically selected resource is found.
Building from source requires Rust 1.97 or newer for the parser dependency.

An ordinary URL in an external script, such as `document.location.href =
'/general/basket.htm'`, resolves against the page that loaded it. If pages at
different depths need different relative URLs, the downloader saves each
distinct version beside the original script and updates those pages' script
tags. The archive can then be served at the domain root or under a GitHub Pages
project path. Module imports and URLs based on `import.meta.url` resolve in the
script's directory. Script integrity hashes that verified the archived bytes
are updated to verify the published copy. Resume can rebuild these copies from
the original replay bytes saved in `.wayback-state/script-sources/`.

Fallback downloads track the exact indexed original URL and timestamp separately
from normalized local paths. A failed replay must not prevent trying another
indexed host, port spelling, or session-query variant that maps to the same local
file. An uncapped exact CDX result that includes redirects can also supply the
successful captures for the same URL and date range during verification.

These encoding and script fixes apply to newly rewritten downloads.
`--recover-existing` does not repair encoding or script corruption
in otherwise usable pages. Preserve the current output and use a new output
directory when testing a fresh download with these fixes. The downloader still
keeps one selected version per URL, not a historical timeline.

If a selected HTML capture is a redirect, a recognized verification screen,
an empty nginx 502 retry page or a stock hosting page, the downloader tries
other captures of that URL within the requested date range. It recognizes
common English templates from ISPmanager, nginx, Apache, cPanel, Plesk and IIS.
A product name or a generic “Coming soon” message alone is insufficient.
If no usable capture is available, the downloader keeps the page, reports it
as unusable and leaves it out of `unreachable.html`.

When a domain changed hands, use `--to` with
the last date you want to preserve. A later owner's working homepage can still
mention the same domain and pass the content checks.

If a selected replay returns 404, 410, or 451 even though CDX listed it as a
successful capture, the downloader tries alternate captures of the same URL.
This applies to buffered pages and streamed files.
When linked discovery finishes, one late pass revisits indexed 404s and empty
lookups for external resources and related-site raster images that are at
least a minute old. For multiple images in the same non-root directory the
downloader can query the directory prefix once and select only the exact
requested URLs. Query-bearing URLs and external resources retain individual
lookups. Size limits, date filters and replay verification still apply.
The downloader never waits just to make a retry eligible.
Recovered pages can contribute additional
links, and successful downloads update the original referring documents.
The late pass excludes 410 and 451 responses. After alternate captures are
exhausted, a digest mismatch gets one additional check of the exact selected
capture at the end of discovery. This check also runs when linked downloads
are disabled. A successful late replay clears the earlier failure. The final
snapshot totals also reflect exact files recovered during static asset recovery.
If no usable replay remains during static-asset recovery, the asset is reported
as unavailable and recovery continues, including when fetching an alias source.
Both normal downloads and `--repair-output` still reach validation and the final
folder-size summary; unresolved references are preserved. Lookup and filesystem
errors are not treated as missing snapshots.
Repeated body-read or decoding failures also trigger alternate-capture lookup.
Alternate body recovery and static-asset evidence searches have no twenty-capture
limit; all eligible indexed candidates can be considered.

The downloader canonicalizes only genuine session query parameters such as
`PHPSESSID=...`, `JSESSIONID=...`, `session_id=...`, and token-valued `sid=...`
so session-only variants map to one local file while keeping content-selecting
parameters (including pagination, sort, ticket, and short numeric `sid` IDs)
as distinct pages. Forum profile, member-list, search,
login, and posting pages are retained when Wayback captured them because they
can contain historical content. Common cPanel/hosting placeholder paths such as
`cgi-sys/`, `img-sys/`, `sys_cpanel/`, `cgi-bin/`, and root `welcome.png` IIS
placeholder images are skipped.

Rewriting a numbered page URL such as `?page=2` can break a legacy click
handler that reads `href.split('?')[1]`. For pages loading a standalone script
with this pattern, the downloader adds a small inline fallback to saved
same-document `p` or `page` links. It keeps the handler's normal result. If the
handler throws a `TypeError`, a click can follow the saved link and a direct
`onclick()` call can navigate to the same page. This does not emulate a live
AJAX backend. Use `--no-rewrite` to preserve the original bytes.

After post-processing, the downloader scans local references in generated HTML,
CSS, and static JavaScript strings. It checks standalone scripts from each
known loading directory. It also reports links that escape a project
subpath, even when a file with the same path exists in the archive. With no
known loading page, it can still check origin-root URLs and module dependencies.
The report includes external frames and computed URL prefixes in recognized
JavaScript network calls. Partial URLs are excluded from asset discovery.
It separates embedded remote assets from recognized trackers and
counts each source file and URL pair once. These are informational findings.
External navigation links are excluded. Validation makes no network requests.
Images without a usable `src` or `srcset` are reported separately. Explicitly
blank decorative slots in hidden controls with `href="#"` are informational.
Nonempty image references are checked even inside hidden elements.
By default validation issues are warnings so partial museum builds can still
finish. Use `--strict-validate-links` to return exit code 2 when missing local
links, mismatched phpBB post fragments, URLs escaping the project,
source-less images, or recognized unusable HTML pages remain, or
`--no-validate-links` to skip the pass.
The summary separates missing link occurrences from distinct missing target
paths. For phpBB spelling mismatches, validation counts each destination page
and requested fragment once across all referring links.
`failed: 0` means no terminal download errors, not a complete mirror.
`retained unusable captures` counts newly saved HTML placeholders for which no
usable fallback was found; their archived bytes are kept instead of deleted.
`unusable HTML files` checks the final output, including files retained from
earlier runs. This is a conservative detector, not a guarantee that every other
saved page contains useful content.

The repair pass only downloads real files that Wayback has captured. It first
tries the site CDX result, then queries likely original URLs for each still
missing static asset. Transient Wayback failures such as timeouts, connection
errors, HTTP 429, and server errors are retried indefinitely with capped
exponential backoff, so long preservation runs do not require manual reruns just
because the Internet Archive was temporarily unavailable. This applies both to
CDX lookups and archived snapshot downloads. When Wayback does not provide a
`Retry-After` header, the backoff grows to a one-day cap. Retry logs include the
attempt number, active route, elapsed retry time, exact delay in seconds, a
readable approximation for long delays, and the underlying network cause.
Repeated retry messages are compacted after the first few attempts, and long TCP
connect failures print a periodic diagnostic telling the user to check network,
firewall, proxy, VPN, or route access to `https://web.archive.org/`. The default
request timeout is 900 seconds and can be changed with `--timeout-seconds`; this
controls one HTTP request, not the delay after a 429. CDX retries share a
process-wide cooldown, so later primary and recovery CDX lookups pause before
sending more requests. Once Wayback accepts a CDX request, that successful
response resets the accumulated exponential backoff so a stale one-day local
delay does not remain in force. This only resets local state; it does not clear
Wayback's server-side rate limit, and a later 429 starts backoff again while the
slower adaptive request spacing remains active. The one-day value caps a single
wait rather than the total retry period. After a day-long cooldown completes,
the downloader resets the exponential penalty for shorter recovery probes but
retains the slower request spacing. It continues until Wayback responds or the
run is cancelled.

If local Wayback access is blocked for a long time, pass `--ssh USER@HOST` to
allow the downloader to retry through that host. Repeat `--ssh` to provide
multiple fallbacks; they are tried in order as the current route fails. SSH
tunnels are started lazily only after a Wayback request hits a retryable failure
such as a timeout, HTTP 429, HTTP 403, or server error. The fallback uses OpenSSH
dynamic forwarding (`ssh -N -D`) and requires non-interactive key or SSH agent
authentication; configure host keys and jump hosts in your normal SSH config.
Tunnel startup waits up to 60 seconds. Failed starts are terminated cleanly, and
temporarily failed SSH routes become eligible again after a cooldown instead of
remaining disabled until the downloader restarts. References whose targets are
not available in Wayback remain in the generated files and are reported by link
validation rather than being deleted.
Direct HTTP 5xx responses receive two retries before starting SSH, avoiding a
sixty-second tunnel startup for brief server failures. HTTP 403/429 can switch
immediately. Failed SSH startup announces its cooldown once; requests made
during that cooldown do not repeat the same message.

For large domains, use `--from`, `--to`, and `--limit` to keep runs focused. The Internet Archive is a shared service, so the downloader intentionally fetches archived files one at a time.

## References

- Internet Archive Wayback CDX Server API: https://github.com/internetarchive/wayback/blob/master/wayback-cdx-server/README.md
- waybackpack on Python: https://github.com/jsvine/waybackpack
- wmd-straw on Ruby: https://github.com/StrawberryMaster/wayback-machine-downloader
- Wayback Machine Downloader on JS: https://github.com/birbwatcher/wayback-machine-downloader

The code is generated by LLM codex.
