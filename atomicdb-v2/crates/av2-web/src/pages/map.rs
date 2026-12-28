//! The conquest map (Max, 28-Dec-2026).  The page is a static shell;
//! `conquest.js` draws `map/<key>/` (`crate::conquest`), which reads the
//! tree as it is now.

use super::Page;
use crate::pages::shell::Meta;

const BODY: &str = r#"<div class="cq-top"><h1>Conquest map</h1><nav id="conquest-line" class="cq-line" aria-label="Current line"></nav></div>
<div id="conquest" class="cq"></div>
<noscript><p>The map needs JavaScript.</p></noscript>"#;

pub fn render() -> Page {
    Page {
        meta: Meta {
            title: "Conquest map \u{b7} AtomicDB".into(),
            description: Some(
                "How much of atomic chess is solved: every opening as a block that fills up as its proof gets closer.".into(),
            ),
            ..Default::default()
        },
        main_class: "conquest-main",
        body: BODY.into(),
        scripts: vec!["conquest.js"],
    }
}
