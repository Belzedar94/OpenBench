//! The document around every page: v1 `atomicdb/base.html`, byte for byte
//! where it can be (same head, header, nav, settings panel, footer and
//! inline scripts), so `atomicdb.css`, `theme.js`, `settings.js` and
//! `notifications.js` work unchanged.
//!
//! A page is rendered in three pieces: everything before the identity zone,
//! the identity zone, and everything after it.  The identity zone is the only
//! part that depends on who is looking (sign-in links or the account's name
//! and bell), so the page cache keeps the two shared pieces and splices the
//! zone in per request (see `server.rs`).

use crate::format::query_value;

/// `&`, `<`, `>`, `"` and `'` escaped: safe in text and in quoted attributes.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

/// What the head of a page says about it.
#[derive(Clone, Debug, Default)]
pub struct Meta {
    pub title: String,
    pub description: Option<String>,
    /// Absolute path of the canonical URL (`/atomicdb/explore/<key>/`).
    pub canonical: Option<String>,
    /// Extra tags for the head (page stylesheets).
    pub extra_head: String,
    /// Scripts after the base scripts at the end of the body.
    pub extra_scripts: String,
    /// The page has islands: load the WASM bundle.
    pub islands: bool,
}

/// Where the approvers' moderation link goes in the shared head: replaced
/// per visitor, by the link or by nothing.
pub const SUGGESTIONS_MARK: &str = "<!--av2:suggestions-->";

/// A signed-in account, as the Django session says (see `auth.rs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub is_staff: bool,
    /// OpenBench `Profile.approver`: may moderate opening names.
    pub approver: bool,
}

/// Who is looking, and where the sign-in links come back to.
#[derive(Clone, Debug, Default)]
pub struct Identity {
    pub user: Option<User>,
    /// The account's notices (bell), when signed in.
    pub notices: Option<crate::read::Notices>,
    /// v1 `identity_next`: the request path, quoted.
    pub next: String,
    /// v1 `suggestions_pending`: the PENDING suggestions, for an approver
    /// only (`None` for everybody else).
    pub suggestions_pending: Option<u64>,
}

impl Identity {
    pub fn anonymous(path_and_query: &str) -> Identity {
        Identity { user: None, notices: None, next: quote_path(path_and_query), suggestions_pending: None }
    }
}

/// v1 base.html's moderation link: `Suggestions`, with ` (N)` when some wait.
pub fn suggestions_link(pending: Option<u64>) -> String {
    match pending {
        None => String::new(),
        Some(0) => "<a href=\"/atomicdb/suggestions/\"\n      >Suggestions</a>".into(),
        Some(n) => format!("<a href=\"/atomicdb/suggestions/\"\n      >Suggestions ({n})</a>"),
    }
}

/// v1 quotes `request.get_full_path()` for the `?next=` links.
pub fn quote_path(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    for b in p.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Asset URLs shared by every page.
#[derive(Clone, Debug, Default)]
pub struct Assets {
    /// v1 `static_version`: first 10 hex characters of a digest of the
    /// static tree, appended as `?v=` so a deploy busts browser caches.
    pub version: String,
    /// The `<link>`/`<script>` tags that load and hydrate the islands.
    pub hydration: String,
    /// `scheme://host` of canonical links (v1 uses the request's own).
    pub origin: String,
}

impl Assets {
    pub fn v(&self) -> String {
        if self.version.is_empty() { String::new() } else { format!("?v={}", self.version) }
    }
}

/// The three pieces of a rendered page.
#[derive(Clone, Debug)]
pub struct Rendered {
    pub head: String,
    pub tail: String,
}

impl Rendered {
    pub fn with_identity(&self, identity: &Identity) -> String {
        let zone = identity_zone(identity);
        let mut s = String::with_capacity(self.head.len() + zone.len() + self.tail.len());
        match self.head.split_once(SUGGESTIONS_MARK) {
            Some((before, after)) => {
                s.push_str(before);
                s.push_str(&suggestions_link(identity.suggestions_pending));
                s.push_str(after);
            }
            None => s.push_str(&self.head),
        }
        s.push_str(&zone);
        s.push_str(&self.tail);
        s
    }
}

const PREPAINT: &str = r##"<script>
(function () {
  var root = document.documentElement;
  var theme = "dark";
  root.classList.add("theme-js");
  try {
    var stored = window.localStorage.getItem("atomicdb-theme");
    if (stored === "light" || stored === "dark") {
      theme = stored;
    } else if (window.matchMedia &&
               window.matchMedia("(prefers-color-scheme: light)").matches) {
      theme = "light";
    }
  } catch (_error) {
    if (window.matchMedia &&
        window.matchMedia("(prefers-color-scheme: light)").matches) {
      theme = "light";
    }
  }
  root.dataset.theme = theme;
  root.style.colorScheme = theme;
  document.getElementById("atomicdb-theme-color").content =
    theme === "light" ? "#f4f3f1" : "#0e0f11";
  try {
    // Opened from a phone's home screen, or with /atomicdb/app/ (phone.js).
    if ((((window.navigator.standalone === true ||
           window.matchMedia("(display-mode: standalone)").matches) &&
          document.querySelector("link[rel=manifest]")) ||
         window.localStorage.getItem("atomicdb-app") === "1") &&
        window.matchMedia("(max-width: 820px)").matches) {
      root.classList.add("phone-app");
      // No zoom with two taps or two fingers.
      document.querySelector("meta[name=viewport]").content += ", maximum-scale=1, user-scalable=no";
    }
  } catch (_error) {}
  try {
    if (window.localStorage.getItem("atomicdb-look") === "classic") {
      root.dataset.look = "classic";
    }
    if (window.localStorage.getItem("atomicdb-fenbox") === "1") {
      root.dataset.fenbox = "1";
    }
  } catch (_error) {}
  try {
    if (window.localStorage.getItem("atomicdb-notation") === "uci") {
      root.dataset.notation = "uci";
    }
  } catch (_error) {}
  try {
    if (window.localStorage.getItem("atomicdb-palette") === "cb") {
      root.dataset.palette = "cb";
    }
  } catch (_error) {}
  try {
    var tint = window.localStorage.getItem("atomicdb-tint");
    if (tint && /^#[0-9a-f]{6}$/i.test(tint)) {
      root.style.setProperty("--tint", tint);
      root.dataset.tint = "custom";
    }
  } catch (_error) {}
  try {
    if (window.localStorage.getItem("atomicdb-checkmarks") === "off") {
      root.dataset.checkmarks = "off";
    }
    if (window.localStorage.getItem("atomicdb-under") === "buttons") {
      root.dataset.under = "buttons";
    }
    if (window.localStorage.getItem("atomicdb-bars") !== "wdl") {
      root.dataset.bars = "best";
    }
    if (window.localStorage.getItem("atomicdb-ticks") === "always") {
      root.dataset.ticks = "always";
    }
  } catch (_error) {}
  try {
    if (window.localStorage.getItem("atomicdb-proofcol") !== "pn") {
      root.dataset.proofcol = "est";
    }
    if (window.localStorage.getItem("atomicdb-movesort") === "est") {
      root.dataset.movesort = "est";
    }
  } catch (_error) {}
  try {
    if (window.localStorage.getItem("atomicdb-wdl-hidden") === "1") {
      var was = (window.localStorage.getItem("atomicdb-hidecols") || "")
        .split(" ").filter(Boolean);
      if (was.indexOf("wdl") < 0) was.push("wdl");
      window.localStorage.setItem("atomicdb-hidecols", was.join(" "));
    }
    window.localStorage.removeItem("atomicdb-wdl-hidden");
  } catch (_error) {}
  try {
    var hide = (window.localStorage.getItem("atomicdb-hidecols") || "")
      .split(" ").filter(function (c) { return /^(state|pn|depth|wdl)$/.test(c); });
    if (hide.length) root.dataset.hidecols = hide.join(" ");
    if (window.localStorage.getItem("atomicdb-howcol") === "1") root.dataset.howcol = "1";
  } catch (_error) {}
  try {
    var gone = (window.localStorage.getItem("atomicdb-hidebtns") || "")
      .split(" ").filter(function (c) { return /^(pv|sweep|all|add)$/.test(c); });
    if (gone.length) root.dataset.hidebtns = gone.join(" ");
  } catch (_error) {}
  try {
    var board = JSON.parse(window.localStorage.getItem("atomicdb-board") || "null");
    var hex = /^#[0-9a-f]{6}$/i;
    if (board && hex.test(board.l) && hex.test(board.d)) {
      root.style.setProperty("--sq-l", board.l);
      root.style.setProperty("--sq-d", board.d);
      root.dataset.board = "custom";
    }
  } catch (_error) {}
}());
</script>"##;

/// v1 `notifications.start_url()`: the "Analyze" link opens the explorer on
/// the start position (`/atomicdb/explore/<sha256 of its canonical FEN>/`),
/// not the home page.
pub const START_EXPLORE_URL: &str = "/atomicdb/explore/b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879/";

const HEADER_START: &str = r##"<header>
  <h1><a class="atomicdb-brand" href="/atomicdb/">Atomic<span>DB</span></a></h1>
  <button type="button" class="nav-toggle" id="nav-toggle" aria-expanded="false" aria-controls="site-nav"><svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true"><path d="M4 7h16M4 12h16M4 17h16" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg><span>Menu</span></button>
  <nav id="site-nav">
    <span class="navgroup">
    <a href="/atomicdb/explore/b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879/">Analyze</a>
    <a href="/atomicdb/queue/">Queue</a>
    <details class="nav-menu" name="nav-menu"><summary>Browse</summary><div class="nav-menu-list">
    <a href="/atomicdb/roots/">Openings</a>
    <a href="/atomicdb/map/">Map</a>
    <a href="/atomicdb/milestones/">Milestones</a>
    <a href="/atomicdb/endgames/">Endgames</a>
    <a href="/atomicdb/campaigns/">Campaigns</a>
    <a href="/atomicdb/contributors/">Contributors</a>
    <form class="nav-user-search" action="/atomicdb/user/" method="get" role="search"><input type="search" name="q" maxlength="64" placeholder="Find user" aria-label="Find a user by name" autocomplete="off" spellcheck="false"></form>
    </div></details>
    <a href="/atomicdb/docs/" title="How AtomicDB works: the queue, the method, the API">Docs</a>
    <details class="nav-menu" id="nav-more" name="nav-menu" data-newest="{{newest}}"><summary>More</summary><div class="nav-menu-list">
    <a class="nav-new" href="/atomicdb/new/">What's new</a>
    <a href="/atomicdb/fun/" title="Atomic chess games to play in the browser">Fun</a>
    <a href="/index/">OpenBench</a>
    </div></details>
"##;

/// The rest of the header after the approvers' moderation link's line.
const HEADER_NAV_REST: &str = r##"    </span>
    <form class="nav-search" id="nav-search" action="/atomicdb/fen/" method="post" role="search"><input type="hidden" name="csrfmiddlewaretoken" value=""><input type="text" name="fen" id="nav-search-box" placeholder="Find an opening" aria-label="Find an opening by name, or open a FEN or a PGN" title="An opening name, a FEN or a PGN. Press / to come here" role="combobox" aria-expanded="false" aria-controls="nav-search-list" aria-autocomplete="list" autocomplete="off" spellcheck="false"><kbd aria-hidden="true">/</kbd><div class="nav-search-list" id="nav-search-list" role="listbox" aria-label="Openings" hidden></div></form>
    <span class="navsep navsep-ext" aria-hidden="true"></span><span class="navgroup navgroup-ext">
    <a class="nav-ext nav-worker" href="/atomicdb/docs/contributing/" title="Help solve atomic chess: what you need and how to start"><svg viewBox="0 0 24 24" width="14" height="14" aria-hidden="true"><path fill="currentColor" d="M13.5 2 4.5 13.5h6L9.5 22l9.5-12h-6.2z"/></svg>Run a worker</a>
    <a class="nav-ext nav-support" href="https://www.gofundme.com/f/keep-atomicdb-online-solving-atomic-chess" rel="noopener" title="AtomicDB runs on one rented server; the fundraiser keeps it online"><svg viewBox="0 0 24 24" width="14" height="14" aria-hidden="true"><path fill="currentColor" d="M12 21s-7.5-4.6-9.6-9.3C.9 8.3 3 4.5 6.7 4.5c2.1 0 3.6 1.1 4.6 2.6.3.4.9.4 1.2 0 1-1.5 2.5-2.6 4.6-2.6 3.7 0 5.8 3.8 4.3 7.2C19.5 16.4 12 21 12 21z"/></svg>Donate</a>
    <a class="nav-ext nav-discord" href="https://discord.gg/YK4wZ3Xtpv" rel="noopener"><svg viewBox="0 0 24 24" width="14" height="14" aria-hidden="true"><path fill="currentColor" d="M20.317 4.3698a19.7913 19.7913 0 00-4.8851-1.5152.0741.0741 0 00-.0785.0371c-.211.3753-.4447.8648-.6083 1.2495-1.8447-.2762-3.68-.2762-5.4868 0-.1636-.3933-.4058-.8742-.6177-1.2495a.077.077 0 00-.0785-.037 19.7363 19.7363 0 00-4.8852 1.515.0699.0699 0 00-.0321.0277C.5334 9.0458-.319 13.5799.0992 18.0578a.0824.0824 0 00.0312.0561c2.0528 1.5076 4.0413 2.4228 5.9929 3.0294a.0777.0777 0 00.0842-.0276c.4616-.6304.8731-1.2952 1.226-1.9942a.076.076 0 00-.0416-.1057c-.6528-.2476-1.2743-.5495-1.8722-.8923a.077.077 0 01-.0076-.1277c.1258-.0943.2517-.1923.3718-.2914a.0743.0743 0 01.0776-.0105c3.9278 1.7933 8.18 1.7933 12.0614 0a.0739.0739 0 01.0785.0095c.1202.099.246.1981.3728.2924a.077.077 0 01-.0066.1276 12.2986 12.2986 0 01-1.873.8914.0766.0766 0 00-.0407.1067c.3604.698.7719 1.3628 1.225 1.9932a.076.076 0 00.0842.0286c1.961-.6067 3.9495-1.5219 6.0023-3.0294a.077.077 0 00.0313-.0552c.5004-5.177-.8382-9.6739-3.5485-13.6604a.061.061 0 00-.0312-.0286zM8.02 15.3312c-1.1825 0-2.1569-1.0857-2.1569-2.419 0-1.3332.9555-2.4189 2.157-2.4189 1.2108 0 2.1757 1.0952 2.1568 2.419 0 1.3332-.9555 2.4189-2.1569 2.4189zm7.9748 0c-1.1825 0-2.1569-1.0857-2.1569-2.419 0-1.3332.9554-2.4189 2.1569-2.4189 1.2108 0 2.1757 1.0952 2.1568 2.419 0 1.3332-.946 2.4189-2.1568 2.4189Z"/></svg>Discord</a>
    </span>
  </nav>
  <div class="identity">
"##;

const SETTINGS_START: &str = r##"    <div class="settings-wrap" id="settings-wrap">
      <button type="button" class="settings-cog" id="settings-cog"
        aria-haspopup="true" aria-expanded="false" aria-controls="settings-panel"
        title="Settings">
        <svg class="settings-icon" viewBox="0 0 24 24" aria-hidden="true">
          <circle cx="12" cy="12" r="3"></circle>
          <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"></path>
        </svg>
        <span class="visually-hidden">Settings</span>
      </button>
      <div class="settings-panel" id="settings-panel" hidden>
        <div class="settings-panel-head">Settings</div>
        <fieldset class="settings-row">
          <legend>Theme</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-theme" value="dark"><span>Dark</span></label>
            <label><input type="radio" name="settings-theme" value="light"><span>Light</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="The colours of the site: black and orange, or the brown and green it had until 2026">
          <legend>Colours</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-look" value="new" checked><span>Black and orange</span></label>
            <label><input type="radio" name="settings-look" value="classic"><span>Classic</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" id="settings-tint-row" title="The colour of links, buttons and light backgrounds. Won and lost keep their own" hidden>
          <legend>Site colour</legend>
          <div class="settings-colours">
            <label><input type="color" id="settings-tint" value="#ff9d2e"><span>Links and buttons</span></label>
            <button type="button" class="settings-reset" id="settings-tint-reset">Reset</button>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="The colours of won and lost: green and red, or blue and orange (easier to tell apart if you are colour-blind)">
          <legend>Won / lost colours</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-palette" value="std" checked><span>Green / red</span></label>
            <label><input type="radio" name="settings-palette" value="cb"><span>Blue / orange</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row">
          <legend>Move notation</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-notation" value="san" checked><span>SAN</span></label>
            <label><input type="radio" name="settings-notation" value="uci"><span>UCI</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="The + or # after a move that gives check or ends the game">
          <legend>Check marks</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-checkmarks" value="on" checked><span>Shown</span></label>
            <label><input type="radio" name="settings-checkmarks" value="off"><span>Hidden</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="Centipawns from the side to move, or pawns from White's side">
          <legend>Eval</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-eval" value="stm"><span>Centipawns</span></label>
            <label><input type="radio" name="settings-eval" value="white" checked><span>Pawns</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="What the explorer's proof column shows: the proof / disproof numbers, or the entropy: log10 of the estimated number of positions in the finished proof (display only)">
          <legend>Proof column</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-proofcol" value="est" checked><span>entropy</span></label>
            <label><input type="radio" name="settings-proofcol" value="pn"><span>pn / dn</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="Order of the explorer's move table: by value (the default), or by entropy from the side to move: cheapest first for the campaign's side, hardest first (no estimate first) for the defender">
          <legend>Sort moves</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-movesort" value="eval" checked><span>By eval</span></label>
            <label><input type="radio" name="settings-movesort" value="est"><span>By entropy</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="Signed in, you can tick moves of a position and request them together: on open positions only, or on solved positions too">
          <legend>Tick moves</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-ticks" value="open" checked><span>Open positions</span></label>
            <label><input type="radio" name="settings-ticks" value="always"><span>Always</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="What one click on Verify PV checks: one line, or every engine line that is at most this many centipawns behind the best one (50 centipawns = 0.50 pawns)">
          <legend>Verify PV</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-pvwithin" value="one" checked><span>One line</span></label>
            <label><input type="radio" name="settings-pvwithin" value="close"><span>Within</span></label>
          </div>
          <label class="settings-cp"><input type="number" id="settings-pvwithin-cp" min="0" max="1000" step="5" value="50" aria-label="Centipawns behind the best line"> cp</label>
        </fieldset>
        <fieldset class="settings-row" title="When a search that you ask for lands, also request analysis along the line it finds, so the whole line gets checked">
          <legend>After my searches</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-then-verify" value="0" checked><span>Nothing more</span></label>
            <label><input type="radio" name="settings-then-verify" value="1"><span>Verify the line</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="For people who run a worker: when you play a move in the explorer, all the moves of the new position that nobody has searched go to your queue as first searches">
          <legend>When I play a move</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-every-move" value="0" checked><span>Nothing more</span></label>
            <label><input type="radio" name="settings-every-move" value="1"><span>Search all new moves</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="Columns shown in the explorer's move table">
          <legend>Explorer columns</legend>
          <div class="settings-cols">
            <label><input type="checkbox" class="settings-col" value="pn" checked><span>Entropy or pn / dn</span></label>
            <label><input type="checkbox" class="settings-col" value="depth" checked><span>Depth</span></label>
            <label title="The bar under each move's eval"><input type="checkbox" class="settings-col" value="wdl" checked><span>Bars under evals</span></label>
            <label title="For solved moves: a proof, a mate an engine found, its own moves, or a tablebase"><input type="checkbox" id="settings-how"><span>How it was solved</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="The bar under each move's eval. Against the best move: the best move has a full bar, and a move 3 pawns behind it has half a bar">
          <legend>Bars show</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-bars" value="best" checked><span>Against best move</span></label>
            <label><input type="radio" name="settings-bars" value="wdl"><span>W/D/L</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="Buttons under the board of an open position. The keys keep working">
          <legend>Explorer buttons</legend>
          <div class="settings-cols">
            <label><input type="checkbox" class="settings-btn" value="pv" checked><span>Verify PV</span></label>
            <label><input type="checkbox" class="settings-btn" value="sweep" checked><span>Sweep line</span></label>
            <label><input type="checkbox" class="settings-btn" value="all" checked><span>Request unanalysed</span></label>
            <label><input type="checkbox" class="settings-btn" value="add" checked><span>Add all replies</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row" title="What the explorer shows under the board: also the texts (keys, visits, engine output), or only the buttons">
          <legend>Under the board</legend>
          <div class="settings-choice">
            <label><input type="radio" name="settings-under" value="all" checked><span>Everything</span></label>
            <label><input type="radio" name="settings-under" value="buttons"><span>Buttons only</span></label>
          </div>
        </fieldset>
        <fieldset class="settings-row settings-keys">
          <legend>Keyboard</legend>
          <button type="button" class="settings-reset" data-keysedit>Change keys</button>
        </fieldset>
        <fieldset class="settings-row settings-board">
          <legend>Board</legend>
          <div class="settings-colours">
            <label><input type="color" id="settings-board-l" value="#d6b98f"><span>Light</span></label>
            <label><input type="color" id="settings-board-d" value="#7d5839"><span>Dark</span></label>
            <label title="Colour of the engine's best-move arrow"><input type="color" id="settings-board-arrow" value="#ff9d2e"><span>Arrow</span></label>
            <button type="button" class="settings-reset" id="settings-board-reset">Reset</button>
          </div>
        </fieldset>
"##;

const HEADER_END: &str = r##"      </div>
    </div>
  </div>
  <button type="button" class="theme-toggle" id="theme-toggle" hidden
    role="switch" aria-checked="true" aria-labelledby="theme-toggle-label"
    title="Switch to light mode">
    <svg class="theme-toggle-sun" viewBox="0 0 24 24" aria-hidden="true">
      <circle cx="12" cy="12" r="4.2"></circle>
      <path d="M12 1.9v2.5M12 19.6v2.5M4.4 4.4l1.8 1.8M17.8 17.8l1.8 1.8M1.9 12h2.5M19.6 12h2.5M4.4 19.6l1.8-1.8M17.8 6.2l1.8-1.8"></path>
    </svg>
    <svg class="theme-toggle-moon" viewBox="0 0 24 24" aria-hidden="true">
      <path d="M20.4 15.5A8.6 8.6 0 0 1 8.5 3.6 8.9 8.9 0 1 0 20.4 15.5z"></path>
    </svg>
    <span class="visually-hidden" id="theme-toggle-label">Dark mode</span>
  </button>
</header>
"##;

const FOOTER: &str = r##"<footer>AtomicDB, a practical solving effort for Atomic Chess. Results are
  labeled "practical", not game-theoretic certificates. Piece set: cburnett
  (lichess), CC BY-SA.</footer>
<script>
(function () {
  var root = document.documentElement;
  window.atomicdbNotation = function (notation) {
    var uci = notation === "uci";
    var nodes = document.querySelectorAll(uci ? "[data-uci]" : "[data-san]");
    Array.prototype.forEach.call(nodes, function (node) {
      if (!node.hasAttribute("data-san")) {
        node.setAttribute("data-san", node.textContent);
      }
      var san = node.getAttribute("data-san");
      var code = node.getAttribute("data-uci");
      var shown = uci ? code : san;
      var other = uci ? san : code;
      if (node.textContent !== shown) node.textContent = shown;
      if (node.title && node.title !== other) node.title = other;
    });
    if (uci) {
      root.dataset.notation = "uci";
    } else {
      delete root.dataset.notation;
    }
    root.classList.add("notation-ready");
    window.atomicdbMarks();
  };
  // Display-only: with check marks hidden, the + / # after a SAN move goes
  // from the page (data-san keeps the marked SAN; the API is unchanged).
  var SAN_MARK = /((?:[KQRBN][a-h]?[1-8]?x?[a-h][1-8]|[a-h](?:x[a-h])?[1-8](?:=[QRBN])?|O-O(?:-O)?))[+#](?=$|[^\w])/g;
  window.atomicdbMarks = function () {
    if (root.dataset.checkmarks !== "off") return;
    if (root.dataset.notation !== "uci") {
      Array.prototype.forEach.call(document.querySelectorAll("[data-san]"), function (node) {
        var bare = node.getAttribute("data-san").replace(/[+#]$/, "");
        if (node.textContent !== bare) node.textContent = bare;
      });
    }
    var scope = document.querySelector("main") || document.body;
    var walk = document.createTreeWalker(scope, NodeFilter.SHOW_TEXT);
    for (var t = walk.nextNode(); t; t = walk.nextNode()) {
      var tag = t.parentNode && t.parentNode.nodeName;
      if (tag === "SCRIPT" || tag === "STYLE" || tag === "TEXTAREA") continue;
      var v = t.nodeValue;
      if (v.indexOf("+") < 0 && v.indexOf("#") < 0) continue;
      var bare2 = v.replace(SAN_MARK, "$1");
      if (bare2 !== v) t.nodeValue = bare2;
    }
  };
  window.atomicdbNotation(root.dataset.notation === "uci" ? "uci" : "san");
  var navToggle = document.getElementById("nav-toggle");
  if (navToggle) {
    navToggle.addEventListener("click", function () {
      var open = document.body.classList.toggle("nav-open");
      navToggle.setAttribute("aria-expanded", open ? "true" : "false");
    });
    // On a phone the name and "Sign out" stand in the menu (vote of
    // 30-Dec-2026), so that the bar is one row.
    var phone = window.matchMedia("(max-width: 560px)");
    var menu = document.getElementById("site-nav");
    var settings = document.getElementById("settings-wrap");
    var own = document.querySelectorAll(".identity-user, .identity-out");
    var place = function () {
      Array.prototype.forEach.call(own, function (el) {
        if (phone.matches) menu.appendChild(el);
        else settings.parentNode.insertBefore(el, settings);
      });
    };
    place();
    if (phone.addEventListener) phone.addEventListener("change", place);
  }
  // A menu of the top bar closes on a click or Escape anywhere else.
  function closeMenus(except) {
    Array.prototype.forEach.call(document.querySelectorAll(".nav-menu[open]"), function (menu) {
      if (menu !== except) menu.open = false;
    });
  }
  document.addEventListener("click", function (event) {
    closeMenus(event.target.closest ? event.target.closest(".nav-menu") : null);
  });
  document.addEventListener("keydown", function (event) {
    if (event.key === "Escape") closeMenus(null);
  });
  // A dot next to "More" until this browser has opened "What's new" (Max,
  // 29-Dec-2026).
  var more = document.getElementById("nav-more");
  if (more) {
    try {
      if (location.pathname === "/atomicdb/new/") window.localStorage.setItem("atomicdb-new-seen", more.dataset.newest);
      more.classList.toggle("has-new", window.localStorage.getItem("atomicdb-new-seen") !== more.dataset.newest);
    } catch (e) { /* no storage: no dot */ }
  }
  window.atomicdbEval = function (mode) {
    var white = mode === "white";
    var nodes = document.querySelectorAll(".ev[data-cp]");
    Array.prototype.forEach.call(nodes, function (node) {
      var cp = parseInt(node.getAttribute("data-cp"), 10);
      var shown = node.getAttribute("data-orig");
      if (white && !isNaN(cp)) {
        var v = node.getAttribute("data-stm") === "b" ? -cp : cp;
        shown = (v > 0 ? "+" : v < 0 ? "−" : "") + (Math.abs(v) / 100).toFixed(2);
        // A move with no eval: only its limit is known (explore.rs no_eval).
        if (node.hasAttribute("data-limit")) {
          // A limit that is a mate carries its label from White's side.
          shown = node.getAttribute("data-white") || (node.getAttribute("data-stm") === "b" ? ">" : "<") + shown;
        }
      }
      if (node.textContent !== shown) node.textContent = shown;
    });
    // A proven result (M3, -TB win) carries its label from White's side.
    Array.prototype.forEach.call(document.querySelectorAll(".ev-proven[data-white]"), function (node) {
      var label = node.getAttribute(white ? "data-white" : "data-orig");
      if (label && node.textContent !== label) node.textContent = label;
    });
    if (white) {
      root.dataset.eval = "white";
    } else {
      delete root.dataset.eval;
    }
  };
  // Pawns, unless this browser chose centipawns (seaside_cliff, 27-Dec-2026).
  var evalMode = "white";
  try {
    if (window.localStorage.getItem("atomicdb-eval") === "stm") evalMode = "stm";
  } catch (_error) {}
  window.atomicdbEval(evalMode);
  // v2: forms carry no per-visitor token in the cached HTML.  Django (4.1+)
  // accepts the raw secret of the csrftoken cookie as the form token, so it
  // is filled in here; a visitor without the cookie gets one minted the way
  // Django mints it (32 characters of [A-Za-z0-9]).
  // Also run again after an in-place navigation (explore-nav.js).
  window.atomicdbCsrf = function () {
    try {
      var m = document.cookie.match(/(?:^|; )csrftoken=([A-Za-z0-9]{32}|[A-Za-z0-9]{64})(?:;|$)/);
      var token = m ? m[1] : "";
      if (!token) {
        var abc = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        var bytes = new Uint8Array(32);
        window.crypto.getRandomValues(bytes);
        for (var i = 0; i < 32; i++) token += abc[bytes[i] % 62];
        document.cookie = "csrftoken=" + token + "; path=/; max-age=31449600; samesite=lax";
      }
      Array.prototype.forEach.call(document.querySelectorAll("input[name=csrfmiddlewaretoken]"), function (f) { f.value = token; });
      // Pages whose scripts read the token from a data attribute (v1
      // `data-csrf="{{ csrf_token }}"`: the Alice Atomic game).
      Array.prototype.forEach.call(document.querySelectorAll("[data-csrf]"), function (e) { e.setAttribute("data-csrf", token); });
    } catch (_error) {}
  };
  window.atomicdbCsrf();
}());
</script>
"##;

const COLUMNS_SCRIPT: &str = r##"<script>
(function () {
  var root = document.documentElement;
  var boxes = document.querySelectorAll(".settings-col");
  function hidden() {
    return (root.dataset.hidecols || "").split(" ").filter(Boolean);
  }
  function apply(list) {
    if (list.length) root.dataset.hidecols = list.join(" ");
    else delete root.dataset.hidecols;
    Array.prototype.forEach.call(boxes, function (box) {
      box.checked = list.indexOf(box.value) < 0;
    });
  }
  apply(hidden());
  var how = document.getElementById("settings-how");
  if (how) how.checked = "howcol" in root.dataset;
  if (how) how.addEventListener("change", function () {
    if (how.checked) root.dataset.howcol = "1";
    else delete root.dataset.howcol;
    try {
      if (how.checked) window.localStorage.setItem("atomicdb-howcol", "1");
      else window.localStorage.removeItem("atomicdb-howcol");
    } catch (_error) {}
  });
  // seaside_cliff, 28-Dec-2026: which buttons stand under the board.
  var btns = document.querySelectorAll(".settings-btn");
  Array.prototype.forEach.call(btns, function (box) {
    box.checked = (root.dataset.hidebtns || "").split(" ").indexOf(box.value) < 0;
    box.addEventListener("change", function () {
      var list = [];
      Array.prototype.forEach.call(btns, function (b) { if (!b.checked) list.push(b.value); });
      if (list.length) root.dataset.hidebtns = list.join(" ");
      else delete root.dataset.hidebtns;
      try {
        if (list.length) window.localStorage.setItem("atomicdb-hidebtns", list.join(" "));
        else window.localStorage.removeItem("atomicdb-hidebtns");
      } catch (_error) {}
    });
  });
  var marks = document.querySelectorAll('input[name="settings-checkmarks"]');
  Array.prototype.forEach.call(marks, function (input) {
    input.checked = input.value === (root.dataset.checkmarks === "off" ? "off" : "on");
    input.addEventListener("change", function () {
      if (!input.checked) return;
      try {
        if (input.value === "off") window.localStorage.setItem("atomicdb-checkmarks", "off");
        else window.localStorage.removeItem("atomicdb-checkmarks");
      } catch (_error) {}
      if (input.value === "off") {
        root.dataset.checkmarks = "off";
        if (window.atomicdbMarks) window.atomicdbMarks();
      } else {
        // The marks were taken out of the page's text: put them back.
        window.location.reload();
      }
    });
  });
  // The tick boxes of a solved position.
  Array.prototype.forEach.call(document.querySelectorAll('input[name="settings-bars"]'), function (input) {
    input.checked = input.value === (root.dataset.bars === "best" ? "best" : "wdl");
    input.addEventListener("change", function () {
      if (!input.checked) return;
      try {
        if (input.value === "wdl") window.localStorage.setItem("atomicdb-bars", "wdl");
        else window.localStorage.removeItem("atomicdb-bars");
      } catch (_error) {}
      if (input.value === "best") root.dataset.bars = "best";
      else delete root.dataset.bars;
    });
  });
  var ticks = document.querySelectorAll('input[name="settings-ticks"]');
  Array.prototype.forEach.call(ticks, function (input) {
    input.checked = input.value === (root.dataset.ticks === "always" ? "always" : "open");
    input.addEventListener("change", function () {
      if (!input.checked) return;
      try {
        if (input.value === "always") window.localStorage.setItem("atomicdb-ticks", "always");
        else window.localStorage.removeItem("atomicdb-ticks");
      } catch (_error) {}
      if (input.value === "always") {
        root.dataset.ticks = "always";
        if (window.atomicdbMultiSelect) window.atomicdbMultiSelect();
      } else {
        window.location.reload();
      }
    });
  });
  // The site's colour: the stylesheet takes its hue (seaside_cliff,
  // 27-Dec-2026).  Hidden where the browser cannot derive colours.
  (function () {
    var row = document.getElementById("settings-tint-row");
    var pick = document.getElementById("settings-tint");
    if (!row || !pick || !window.CSS || !CSS.supports("color", "oklch(from red l c h)")) return;
    var green = pick.value;
    row.hidden = false;
    pick.value = root.style.getPropertyValue("--tint") || green;
    function use(tint) {
      if (tint) root.style.setProperty("--tint", tint);
      else root.style.removeProperty("--tint");
      if (tint) root.dataset.tint = "custom";
      else delete root.dataset.tint;
      try {
        if (tint) window.localStorage.setItem("atomicdb-tint", tint);
        else window.localStorage.removeItem("atomicdb-tint");
      } catch (_error) {}
    }
    pick.addEventListener("input", function () { use(pick.value); });
    document.getElementById("settings-tint-reset").addEventListener("click", function () {
      pick.value = green;
      use("");
    });
  })();
  // The "?" of pages::help closes on a click elsewhere and on Escape.
  function closeHelp(but) {
    Array.prototype.forEach.call(document.querySelectorAll(".help[open]"), function (help) {
      if (but && help.contains(but)) return;
      help.open = false;
    });
  }
  document.addEventListener("click", function (event) { closeHelp(event.target); });
  document.addEventListener("keydown", function (event) {
    var help = event.key === "Escape" && document.querySelector(".help[open]");
    if (!help) return;
    closeHelp(null);
    help.querySelector("summary").focus();
  });
  // Under the board: everything, or the buttons without the texts
  // (seaside_cliff, 26-Dec-2026).
  var under = document.querySelectorAll('input[name="settings-under"]');
  Array.prototype.forEach.call(under, function (input) {
    input.checked = input.value === (root.dataset.under === "buttons" ? "buttons" : "all");
    input.addEventListener("change", function () {
      if (!input.checked) return;
      try {
        if (input.value === "buttons") window.localStorage.setItem("atomicdb-under", "buttons");
        else window.localStorage.removeItem("atomicdb-under");
      } catch (_error) {}
      if (input.value === "buttons") root.dataset.under = "buttons";
      else delete root.dataset.under;
    });
  });
  // How many lines one "Verify PV" click checks.
  (function () {
    var cp = document.getElementById("settings-pvwithin-cp");
    var pick = document.querySelectorAll('input[name="settings-pvwithin"]');
    if (!cp || !pick.length) return;
    var kept = null;
    try { kept = window.localStorage.getItem("atomicdb-pvwithin"); } catch (_error) {}
    if (kept !== null && /^\d{1,4}$/.test(kept)) cp.value = kept;
    else kept = null;
    Array.prototype.forEach.call(pick, function (input) {
      input.checked = input.value === (kept === null ? "one" : "close");
      input.addEventListener("change", save);
    });
    cp.addEventListener("change", save);
    function save() {
      var close = Array.prototype.some.call(pick, function (i) { return i.checked && i.value === "close"; });
      var n = Math.min(1000, Math.max(0, Math.round(Number(cp.value)) || 0));
      cp.value = n;
      try {
        if (close) window.localStorage.setItem("atomicdb-pvwithin", String(n));
        else window.localStorage.removeItem("atomicdb-pvwithin");
      } catch (_error) {}
      // The button names its number of lines when the page loads.
      if (document.getElementById("pvbtn")) window.location.reload();
    }
  })();
  // The site's colours, and "verify the line" of the explorer's requests.
  function choice(name, value, change) {
    Array.prototype.forEach.call(document.querySelectorAll('input[name="' + name + '"]'), function (input) {
      input.checked = input.value === value;
      input.addEventListener("change", function () { if (input.checked) change(input.value); });
    });
  }
  function keep(key, value) {
    try {
      if (value) window.localStorage.setItem(key, value);
      else window.localStorage.removeItem(key);
    } catch (_error) {}
  }
  choice("settings-look", root.dataset.look === "classic" ? "classic" : "new", function (look) {
    keep("atomicdb-look", look === "classic" ? look : "");
    window.location.reload();
  });
  var verify = "0";
  try { if (window.localStorage.getItem("atomicdb-then-verify") === "1") verify = "1"; } catch (_error) {}
  choice("settings-then-verify", verify, function (on) { keep("atomicdb-then-verify", on === "1" ? on : ""); });
  var every = "0";
  try { if (window.localStorage.getItem("atomicdb-every-move") === "1") every = "1"; } catch (_error) {}
  choice("settings-every-move", every, function (on) { keep("atomicdb-every-move", on === "1" ? on : ""); });
  // The explorer's proof column: the display-only estimate of the proof work
  // left ("entropy", since the vote of 30-Dec-2026) or pn / dn.
  var proofcol = document.querySelectorAll('input[name="settings-proofcol"]');
  Array.prototype.forEach.call(proofcol, function (input) {
    input.checked = input.value === (root.dataset.proofcol === "est" ? "est" : "pn");
    input.addEventListener("change", function () {
      if (!input.checked) return;
      try {
        window.localStorage.setItem("atomicdb-proofcol", input.value);
      } catch (_error) {}
      if (input.value === "est") root.dataset.proofcol = "est";
      else delete root.dataset.proofcol;
    });
  });
  // The explorer's move table by entropy or by value (the server's order).
  // By entropy, from the side to move (the table's data-entropy-sort):
  // finite estimates first, the attacker ascending (cheapest first), the
  // defender descending; then the infinite and the missing ones together.
  // Ties keep the server's (value) order.  Re-applied when the in-place
  // navigation swaps the table.
  function sortMoves() {
    var mode = root.dataset.movesort === "est" ? "est" : "eval";
    Array.prototype.forEach.call(document.querySelectorAll(".movecols table > tbody"), function (tb) {
      if (tb.dataset.sorted === mode) return;
      var rows = Array.prototype.slice.call(tb.children, 1);
      rows.forEach(function (r, i) { if (!r.dataset.ord) r.dataset.ord = String(i); });
      var desc = tb.parentNode && tb.parentNode.getAttribute("data-entropy-sort") === "desc";
      // jean, 3-Dec: finite estimates first (ascending for the attacker,
      // descending for the defender), then the infinite and the missing
      // ones together, tied, in the value order: a bad move must not sit
      // on top only because the good ones are not explored yet.
      function key(r) {
        var v = r.getAttribute("data-est");
        var n = v === null || v === "inf" ? Infinity : parseFloat(v);
        if (isNaN(n) || n === Infinity) return [1, 0];
        return [0, desc ? -n : n];
      }
      // data-est is the value the cell shows (log10, one decimal), so two
      // rows that look tied are tied.  By value, rows of the same score (a
      // run of the server's order) are ordered by entropy the same way.
      var byOrd = rows.slice().sort(function (a, b) { return Number(a.dataset.ord) - Number(b.dataset.ord); });
      var group = {}, g = 0, prev = null;
      byOrd.forEach(function (r) {
        var s = r.getAttribute("data-score");
        if (s === null || s !== prev) g++;
        prev = s;
        group[r.dataset.ord] = g;
      });
      rows.sort(function (a, b) {
        // The groups at the end of the table (explore.js) stay there.
        var ta = Number(a.dataset.tail || 0), tz = Number(b.dataset.tail || 0);
        if (ta !== tz) return ta - tz;
        if (ta) return Number(a.dataset.ord) - Number(b.dataset.ord);
        if (mode === "eval") {
          var ga = group[a.dataset.ord], gb = group[b.dataset.ord];
          if (ga !== gb) return ga - gb;
        }
        var ka = key(a), kb = key(b);
        if (ka[0] !== kb[0]) return ka[0] - kb[0];
        if (ka[1] !== kb[1]) return ka[1] - kb[1];
        return Number(a.dataset.ord) - Number(b.dataset.ord);
      });
      tb.dataset.sorted = mode;
      rows.forEach(function (r) { tb.appendChild(r); });
      // jean, 3-Dec: sorted by entropy, the board's arrow follows the top
      // row (a move with a finite estimate); by value, the server's arrow.
      var top = mode === "est" && rows.length && key(rows[0])[0] === 0 ? rows[0].querySelector("[data-uci]") : null;
      // Torom, 4-Dec: by value, equal scores are ordered by entropy above,
      // so when the server's arrow move ties with the top row the arrow
      // follows the top row (else the top row and the arrow disagree).
      if (mode === "eval" && rows.length) {
        var board = document.querySelector("[data-best-move]");
        var best = board ? board.getAttribute("data-best-move") : "";
        var first = rows[0].querySelector("[data-uci]");
        var bestRow = best ? rows.filter(function (r) { var u = r.querySelector("[data-uci]"); return u && u.getAttribute("data-uci") === best; })[0] : null;
        if (first && bestRow && bestRow !== rows[0] && group[bestRow.dataset.ord] === group[rows[0].dataset.ord]) top = first;
      }
      window.__av2ArrowMove = top ? top.getAttribute("data-uci") : "";
      try { window.dispatchEvent(new CustomEvent("atomicdb-arrow-move")); } catch (_error) {}
    });
  }
  window.atomicdbSortMoves = sortMoves;
  sortMoves();
  if (window.MutationObserver && document.body) {
    new MutationObserver(sortMoves).observe(document.body, { childList: true, subtree: true });
  }
  var palette = document.querySelectorAll('input[name="settings-palette"]');
  Array.prototype.forEach.call(palette, function (input) {
    input.checked = input.value === (root.dataset.palette === "cb" ? "cb" : "std");
    input.addEventListener("change", function () {
      if (!input.checked) return;
      try {
        if (input.value === "cb") window.localStorage.setItem("atomicdb-palette", "cb");
        else window.localStorage.removeItem("atomicdb-palette");
      } catch (_error) {}
      if (input.value === "cb") root.dataset.palette = "cb";
      else delete root.dataset.palette;
    });
  });
  var movesort = document.querySelectorAll('input[name="settings-movesort"]');
  Array.prototype.forEach.call(movesort, function (input) {
    input.checked = input.value === (root.dataset.movesort === "est" ? "est" : "eval");
    input.addEventListener("change", function () {
      if (!input.checked) return;
      try {
        if (input.value === "est") window.localStorage.setItem("atomicdb-movesort", "est");
        else window.localStorage.removeItem("atomicdb-movesort");
      } catch (_error) {}
      if (input.value === "est") root.dataset.movesort = "est";
      else delete root.dataset.movesort;
      sortMoves();
    });
  });
  Array.prototype.forEach.call(boxes, function (box) {
    box.addEventListener("change", function () {
      var list = [];
      Array.prototype.forEach.call(boxes, function (b) {
        if (!b.checked) list.push(b.value);
      });
      apply(list);
      try {
        if (list.length) window.localStorage.setItem("atomicdb-hidecols", list.join(" "));
        else window.localStorage.removeItem("atomicdb-hidecols");
      } catch (_error) {}
    });
  });
}());
</script>
</body>
</html>
"##;

/// The identity zone: sign-in links, or the account's name, bell and sign
/// out, then the settings cog (whose "Account settings" link is for
/// accounts only).
pub fn identity_zone(id: &Identity) -> String {
    let mut s = String::with_capacity(SETTINGS_START.len() + 2048);
    match &id.user {
        Some(u) => {
            // The bell (v1 base.html): the account's latest notices, read or
            // not, and the unseen count on the badge (99+ above 99).
            let notices = id.notices.clone().unwrap_or_default();
            let unseen = notices.unseen;
            let count = if unseen >= crate::read::UNSEEN_CAP { format!("{}+", crate::read::UNSEEN_CAP) } else { unseen.to_string() };
            let quiet = if unseen > 0 { format!("Notifications, {count} new") } else { "Notifications".into() };
            let badge = if unseen > 99 { "99+".to_string() } else { unseen.to_string() };
            s.push_str(&format!(
                r#"    <div class="bell-wrap" id="bell-wrap">
      <a class="bell" id="bell" href="/atomicdb/notifications/"
        aria-haspopup="true" aria-expanded="false" aria-controls="bell-panel"
        title="Notifications">
        <svg class="bell-icon" viewBox="0 0 24 24" aria-hidden="true">
          <path d="M18 15.4V10a6 6 0 1 0-12 0v5.4l-1.5 2.1h15z"></path>
          <path d="M9.8 20.4a2.4 2.4 0 0 0 4.4 0"></path>
        </svg>
        <span class="visually-hidden" data-quiet="Notifications">{quiet}</span>
"#
            ));
            if unseen > 0 {
                s.push_str(&format!("        <span class=\"bell-badge\" aria-hidden=\"true\" title=\"{count} unread\">{badge}</span>\n"));
            }
            s.push_str("      </a>\n      <div class=\"bell-panel\" id=\"bell-panel\" hidden>\n        <div class=\"bell-panel-head\"><span>Notifications</span>\n");
            if unseen > 0 {
                s.push_str(&format!(
                    "          <form class=\"bell-markall\" method=\"post\" action=\"/atomicdb/notifications/\"><input type=\"hidden\" name=\"csrfmiddlewaretoken\" value=\"\">\n            <input type=\"hidden\" name=\"back\" value=\"{}\">\n            <button type=\"submit\">Mark all read</button>\n          </form>\n",
                    esc(&id.next)
                ));
            }
            s.push_str("        </div>\n        <ul class=\"bell-list\">\n");
            if notices.rows.is_empty() {
                s.push_str("          <li class=\"bell-empty\">Nothing yet. Request an analysis: the results\n            worth a look show up here.</li>\n");
            }
            for n in &notices.rows {
                let place = n.place();
                let line = if place.is_empty() { String::new() } else { format!(" \u{b7} {}", esc(&place)) };
                s.push_str(&format!(
                    "          <li class=\"bell-item{}\">\n            <a href=\"{}\" title=\"{}\">\n              <span class=\"bell-line\"><b>{}</b>{line}</span>\n              <span class=\"bell-when\">{}</span>\n            </a>\n          </li>\n",
                    if n.seen { "" } else { " unseen" },
                    esc(&n.href()),
                    esc(&n.full),
                    esc(&n.what),
                    esc(&n.ago)
                ));
            }
            s.push_str(
                "        </ul>\n        <div class=\"bell-foot\"><a href=\"/atomicdb/notifications/\">See all</a><a href=\"/atomicdb/following/\">Lines I follow</a></div>\n      </div>\n    </div>\n",
            );
            s.push_str(&format!(
                "    <a class=\"identity-user\" href=\"/atomicdb/me/\"\n      title=\"Your AtomicDB contributions\">{}</a>\n    <form class=\"identity-out\" method=\"post\" action=\"/logout/\"><input type=\"hidden\" name=\"csrfmiddlewaretoken\" value=\"\"><input type=\"hidden\" name=\"next\" value=\"{}\"><button type=\"submit\" class=\"identity-link\">Sign out</button></form>\n",
                esc(&u.username),
                esc(&id.next)
            ));
        }
        None => {
            s.push_str(&format!(
                "    <a class=\"identity-link\" href=\"/login/?next={n}\">Sign in</a>\n    <a class=\"identity-link identity-cta\" href=\"/register/?next={n}\">Register</a>\n",
                n = esc(&id.next)
            ));
        }
    }
    s.push_str(SETTINGS_START);
    if id.user.is_some() {
        s.push_str("        <a class=\"settings-link\" href=\"/atomicdb/notifications/settings/\">Account settings</a>\n");
    }
    s
}

/// Who gets the site as an app on a phone (Max and jean_heibig, 30-Dec-2026).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhoneApp {
    Off,
    /// `AV2_PHONE_APP=try`: who opens its link, `/atomicdb/app/`, until it has
    /// its icon.
    Link,
    /// `AV2_PHONE_APP=1`: every page offers it to a phone.
    Everybody,
}

pub fn phone_app() -> PhoneApp {
    static WHO: std::sync::OnceLock<PhoneApp> = std::sync::OnceLock::new();
    *WHO.get_or_init(|| phone_app_of(&std::env::var("AV2_PHONE_APP").unwrap_or_default()))
}

fn phone_app_of(v: &str) -> PhoneApp {
    match v.trim() {
        "1" => PhoneApp::Everybody,
        "try" => PhoneApp::Link,
        _ => PhoneApp::Off,
    }
}

/// What a phone reads before it adds the site to the home screen.  Safari has
/// its own words for it.
pub(super) fn app_links(v: &str) -> String {
    [
        format!("<link rel=\"manifest\" href=\"/static/atomicdb/app.webmanifest{v}\">\n"),
        format!("<link rel=\"apple-touch-icon\" href=\"/static/atomicdb/app-180.png{v}\">\n"),
        "<meta name=\"apple-mobile-web-app-capable\" content=\"yes\">\n".into(),
        "<meta name=\"apple-mobile-web-app-title\" content=\"AtomicDB\">\n".into(),
        "<meta name=\"apple-mobile-web-app-status-bar-style\" content=\"black\">\n".into(),
    ]
    .concat()
}

/// Render the document around `main_html` (the content of `<main>`).
pub fn document(meta: &Meta, assets: &Assets, main_class: &str, main_html: &str) -> Rendered {
    let v = assets.v();
    let mut head = String::with_capacity(16 * 1024 + main_html.len());
    head.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<meta name=\"color-scheme\" content=\"dark light\">\n<meta name=\"theme-color\" id=\"atomicdb-theme-color\" content=\"#0e0f11\">\n");
    head.push_str(&format!("<title>{}</title>\n", esc(&meta.title)));
    let description = meta.description.as_deref().unwrap_or(
        "AtomicDB, a community effort to practically solve Atomic Chess: explore the opening tree, engine evaluations, proven lines and named openings.",
    );
    head.push_str(&format!("<meta name=\"description\" content=\"{}\">\n", esc(description)));
    if let Some(c) = &meta.canonical {
        head.push_str(&format!("<link rel=\"canonical\" href=\"{}{}\">\n", esc(&assets.origin), esc(c)));
    }
    head.push_str(&format!("<link rel=\"icon\" type=\"image/svg+xml\" href=\"/static/atomicdb/favicon.svg{v}\">\n"));
    if phone_app() == PhoneApp::Everybody {
        head.push_str(&app_links(&v));
    }
    head.push_str(PREPAINT);
    head.push('\n');
    head.push_str(&format!(
        "<link rel=\"stylesheet\" href=\"/static/atomicdb/vendor/chessground/chessground.base.css{v}\">\n<link rel=\"stylesheet\" href=\"/static/atomicdb/vendor/chessground/chessground.brown.css{v}\">\n<link rel=\"stylesheet\" href=\"/static/atomicdb/vendor/chessground/chessground.cburnett.css{v}\">\n<link rel=\"stylesheet\" href=\"/static/atomicdb/atomicdb.css{v}\">\n<script src=\"/static/atomicdb/theme.js{v}\" defer></script>\n<script src=\"/static/atomicdb/notifications.js{v}\" defer></script>\n<script src=\"/static/atomicdb/settings.js{v}\" defer></script>\n<script src=\"/static/atomicdb/search.js{v}\" defer></script>\n"
    ));
    head.push_str(&meta.extra_head);
    if meta.islands {
        head.push_str(&assets.hydration);
    }
    head.push_str("</head>\n<body>\n");
    head.push_str(&HEADER_START.replace("{{newest}}", &super::whats_new::newest()));
    // The moderation link's line, filled per visitor
    // (`Rendered::with_identity`), on every page (math_god, 30-Dec-2026).
    head.push_str("    ");
    head.push_str(SUGGESTIONS_MARK);
    head.push('\n');
    head.push_str(HEADER_NAV_REST);
    let mut tail = String::with_capacity(main_html.len() + 8 * 1024);
    tail.push_str(HEADER_END);
    tail.push_str(&format!("<main class=\"{}\">", esc(main_class)));
    tail.push_str(main_html);
    tail.push_str("</main>\n");
    tail.push_str(FOOTER);
    tail.push_str(&meta.extra_scripts);
    tail.push_str(COLUMNS_SCRIPT);
    Rendered { head, tail }
}

/// `?play=` value for a route.
pub fn play_param(route: &[String]) -> String {
    query_value(&route.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// midbored, 16-Dec-2026: the Pawns setting turns the proven labels
    /// (M3, -TB win) to White's side with the cp, and back.
    #[test]
    fn the_eval_setting_turns_proven_labels() {
        assert!(FOOTER.contains("querySelectorAll(\".ev-proven[data-white]\")"));
        assert!(FOOTER.contains("node.getAttribute(white ? \"data-white\" : \"data-orig\")"));
    }

    #[test]
    fn escapes() {
        assert_eq!(esc(r#"a<b>&"c'"#), "a&lt;b&gt;&amp;&quot;c&#x27;");
    }

    /// The app's files are there, and the manifest names them.
    #[test]
    fn the_phone_app_has_its_files() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../atomicdb/static/atomicdb/");
        let m: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(format!("{dir}app.webmanifest")).unwrap()).unwrap();
        assert_eq!(m["display"], "standalone");
        assert_eq!(m["start_url"], "/atomicdb/app/");
        assert_eq!([phone_app_of("1"), phone_app_of("try"), phone_app_of("")], [PhoneApp::Everybody, PhoneApp::Link, PhoneApp::Off]);
        for i in m["icons"].as_array().unwrap() {
            let name = i["src"].as_str().unwrap().strip_prefix("/static/atomicdb/").unwrap();
            assert!(std::path::Path::new(&format!("{dir}{name}")).exists(), "{name}");
        }
        let links = app_links("?v=1");
        assert!(links.contains("/static/atomicdb/app.webmanifest?v=1") && links.contains("/static/atomicdb/app-180.png?v=1"));
        assert!(std::path::Path::new(&format!("{dir}app-180.png")).exists());
        assert!(PREPAINT.contains("display-mode: standalone") && PREPAINT.contains("phone-app"));
    }

    #[test]
    fn identity_zone_switches() {
        let anon = identity_zone(&Identity::anonymous("/atomicdb/roots/?sort=name"));
        assert!(anon.contains("/login/?next=/atomicdb/roots/%3Fsort%3Dname"));
        assert!(!anon.contains("Account settings"));
        let user = Identity {
            user: Some(User { id: 1, username: "a<b".into(), is_staff: false, approver: false }),
            notices: None,
            next: "/x/".into(),
            suggestions_pending: None,
        };
        let z = identity_zone(&user);
        assert!(z.contains("a&lt;b") && z.contains("Account settings") && z.contains("Sign out"));
    }

    #[test]
    fn suggestions_link_per_visitor() {
        let meta = Meta { title: "T".into(), ..Default::default() };
        let r = document(&meta, &Assets::default(), "", "");
        let anon = r.with_identity(&Identity::anonymous("/atomicdb/"));
        assert!(!anon.contains("Suggestions") && !anon.contains(SUGGESTIONS_MARK));
        assert!(anon.contains(">OpenBench</a>\n    </div></details>\n    \n    </span>"), "nothing after the menu");
        let approver = Identity { suggestions_pending: Some(3), ..Identity::anonymous("/atomicdb/") };
        let page = r.with_identity(&approver);
        assert!(
            page.contains(
                ">OpenBench</a>\n    </div></details>\n    <a href=\"/atomicdb/suggestions/\"\n      >Suggestions (3)</a>\n    </span>"
            ),
            "in sight, not in a menu"
        );
        let none_waiting = Identity { suggestions_pending: Some(0), ..Identity::anonymous("/atomicdb/") };
        assert!(r.with_identity(&none_waiting).contains(">Suggestions</a>"));
    }

    #[test]
    fn document_pieces() {
        let r = document(&Meta { title: "T".into(), ..Default::default() }, &Assets::default(), "", "<p>x</p>");
        let page = r.with_identity(&Identity::anonymous("/atomicdb/"));
        assert!(page.starts_with("<!DOCTYPE html>"));
        assert!(page.contains("<main class=\"\"><p>x</p></main>"));
        assert!(page.ends_with("</html>\n"));
    }

    /// The top bar (math_god, 29-Dec-2026): the docs and "Run a worker" in
    /// sight, two menus.  Analyze is the explorer on the start position
    /// (torom, 1-Dec-2026).
    #[test]
    fn the_top_bar_shows_the_worker_link_and_two_menus() {
        let r = document(&Meta { title: "T".into(), ..Default::default() }, &Assets::default(), "", "");
        let page = r.with_identity(&Identity::anonymous("/atomicdb/"));
        let nav = &page[page.find("<nav id=\"site-nav\">").unwrap()..page.find("</nav>").unwrap()];
        let hrefs = |s: &str| -> Vec<String> { s.split("href=\"").skip(1).map(|s| s[..s.find('"').unwrap()].to_string()).collect() };
        let mut menus = Vec::new();
        let mut rest = nav.to_string();
        while let Some(i) = rest.find("<details") {
            let j = rest.find("</details>").unwrap();
            menus.push(hrefs(&rest[i..j]));
            rest.replace_range(i..j + "</details>".len(), "");
        }
        assert_eq!(
            hrefs(&rest),
            [
                START_EXPLORE_URL,
                "/atomicdb/queue/",
                "/atomicdb/docs/",
                "/atomicdb/docs/contributing/",
                "https://www.gofundme.com/f/keep-atomicdb-online-solving-atomic-chess",
                "https://discord.gg/YK4wZ3Xtpv",
            ]
        );
        assert_eq!(
            menus,
            [
                vec![
                    "/atomicdb/roots/",
                    "/atomicdb/map/",
                    "/atomicdb/milestones/",
                    "/atomicdb/endgames/",
                    "/atomicdb/campaigns/",
                    "/atomicdb/contributors/"
                ],
                vec!["/atomicdb/new/", "/atomicdb/fun/", "/index/"],
            ]
        );
        assert!(nav.contains(">Docs</a>") && nav.contains("name=\"q\""), "{nav}");
        assert!(nav.contains(&format!("data-newest=\"{}\"", super::super::whats_new::newest())), "{nav}");
    }

    #[test]
    fn check_marks_are_a_browser_setting() {
        let r = document(&Meta { title: "T".into(), ..Default::default() }, &Assets::default(), "", "");
        let page = r.with_identity(&Identity::anonymous("/atomicdb/"));
        // Default on; "off" kept in localStorage, applied before paint and
        // by the panel's radio; the SAN served stays marked.
        assert!(page.contains(r#"name="settings-checkmarks" value="on" checked"#));
        assert!(page.contains(r#"localStorage.getItem("atomicdb-checkmarks") === "off""#));
        assert!(page.contains("window.atomicdbMarks = function"));
        assert!(page.contains(r#"localStorage.setItem("atomicdb-checkmarks", "off")"#));
        // seaside_cliff, 23-Dec-2026: tick boxes on solved positions, off
        // unless the browser says so.
        assert!(page.contains(r#"name="settings-ticks" value="open" checked"#));
        assert!(page.contains(r#"localStorage.getItem("atomicdb-ticks") === "always""#));
        // seaside_cliff, 11-Dec-2026: one click on "Verify PV" for every
        // line close to the best, off unless the browser says so.
        assert!(page.contains(r#"name="settings-pvwithin" value="one" checked"#));
        assert!(page.contains(r#"window.localStorage.setItem("atomicdb-pvwithin", String(n))"#));
        // jean_heibig, 31-Dec-2026: every unsearched move of a position one
        // opens; off unless the browser says so.
        assert!(page.contains(r#"name="settings-every-move" value="0" checked"#));
        assert!(page.contains(r#"keep("atomicdb-every-move", on === "1" ? on : "")"#));
        for src in [include_str!("../../assets/multiselect.js"), include_str!("../../assets/explore-nav.js")] {
            assert!(src.contains("localStorage.getItem('atomicdb-every-move') === '1'"));
        }
    }

    /// The start position's key, as the store computes it.
    #[cfg(feature = "store")]
    #[test]
    fn analyze_opens_the_start_position() {
        assert_eq!(START_EXPLORE_URL, format!("/atomicdb/explore/{}/", av2_chess::root_key().to_hex()));
    }
}

#[cfg(test)]
mod est_proof_settings_tests {
    use super::*;

    /// The blue and orange palette: offered, remembered, restored before the
    /// first paint, and known to the style sheet.
    #[test]
    fn the_settings_offer_colours_without_red_and_green() {
        assert!(SETTINGS_START.contains("name=\"settings-palette\" value=\"std\" checked"));
        assert!(SETTINGS_START.contains("name=\"settings-palette\" value=\"cb\""));
        assert!(COLUMNS_SCRIPT.contains("atomicdb-palette") && COLUMNS_SCRIPT.contains("dataset.palette"));
        // The site's colour, before the first paint and from Settings.
        assert!(PREPAINT.contains("atomicdb-tint") && COLUMNS_SCRIPT.contains("atomicdb-tint"));
        let css = include_str!("../../../../../atomicdb/static/atomicdb/atomicdb.css");
        assert!(css.contains(":root[data-palette=\"cb\"][data-theme=\"light\"]"));
        assert!(css.contains(":root[data-tint][data-theme=\"light\"]"));
    }

    /// The proof column switch and the "sort by est. proof" toggle, both
    /// remembered in localStorage and restored before the first paint.
    #[test]
    fn the_settings_offer_the_proof_column_and_the_sort() {
        assert!(SETTINGS_START.contains("name=\"settings-proofcol\" value=\"est\""));
        assert!(SETTINGS_START.contains("name=\"settings-movesort\" value=\"eval\" checked"));
        assert!(SETTINGS_START.contains("name=\"settings-movesort\" value=\"est\""));
        assert!(COLUMNS_SCRIPT.contains("atomicdbSortMoves") && COLUMNS_SCRIPT.contains("atomicdb-movesort"));
        assert!(COLUMNS_SCRIPT.contains("data-est") && COLUMNS_SCRIPT.contains("data-entropy-sort"));
        // By value, a run of equal scores is ordered by entropy.
        assert!(COLUMNS_SCRIPT.contains("data-score") && COLUMNS_SCRIPT.contains("group[r.dataset.ord]"));
        // Sorted by entropy, the board's arrow follows the top row.
        assert!(COLUMNS_SCRIPT.contains("__av2ArrowMove") && COLUMNS_SCRIPT.contains("atomicdb-arrow-move"));
    }
}
