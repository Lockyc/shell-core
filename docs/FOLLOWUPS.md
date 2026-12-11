---
type: roadmap
links:
  - rel: part-of
    to: CLAUDE.md
---

# Follow-ups

- **A page can read the sentinel key.** `escape-click.js`'s `escapeTo` carries the key in a
  main-frame `location.href` navigation, and this Mac's WKWebView implements the Navigation API: a
  page on an https origin that registers `navigation.addEventListener('navigate', …)` receives
  `destination.url`, `k=` included, on the first cross-host click. With it the page can forge any
  key-verified sentinel for that tab (an app's notify and badge sentinels, browser escapes), so
  `sentinel_key_ok` doesn't stop a hostile page. Measured in a `tests/pages.rs` case loading a
  blank page with an `https://` base URL; under `loadHTMLString` with no base URL the API stays
  inactive and the case passes vacuously. Unlock: a channel the page can't observe — the click
  script in an isolated `WKContentWorld` posting to a script-message handler — wired in shell-core
  and each consuming app's content webviews, then that test case asserting the key never reaches
  a page listener.
- **Drop `register_plugins`' `skip_labels` parameter.** No consumer uses it (every app passes `&[]`), so it and its plumbing are dead: `geometry::plugin`'s `skip_labels` parameter, `skip_list`, and the skip-list half of `exclusion_covers_home_and_the_skip_list_but_not_an_ordinary_or_detached_window`. Removing it changes `register_plugins`' signature, which forces a re-pin of every app. Unlock: the next shell-core bump that is already API-breaking for every app; ride along with it, never cut a bump for this alone. Then drop the argument at each app's call site in that same re-pin, and the `skip_labels` mentions in CLAUDE.md and the README.
- **A re-pointed config symlink stops hot-reloading.** `watch` fixes the symlink's target at startup, so after the link is re-pointed, edits to its new target don't reload until the next launch. Unlock: re-canonicalize on a link event and watch the new target's directory.
