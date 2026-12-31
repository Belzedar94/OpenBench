//! `/atomicdb/app/`: the link to the site as an app on a phone (Max and
//! jean_heibig, 30-Dec-2026).  It opens the app in the tab, and says how to put
//! it on the home screen; opened from there it goes straight on.  A computer
//! shows a QR code of this page instead (Max, 31-Dec-2026): `app-qr.svg` says
//! `https://belzedar.duckdns.org/atomicdb/app/`.
use super::shell::{Meta, PhoneApp, app_links, phone_app};
use super::{Page, html};
use leptos::prelude::*;

const START: &str = "/atomicdb/explore/b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879/";

/// The browser remembers that the app was asked for: the home screen of an
/// iPhone keeps its own memory, so it asks here again.
const SCRIPT: &str = r#"<script>
(function () {
  var open = document.querySelector(".app-open");
  var ask = function () { try { window.localStorage.setItem("atomicdb-app", "1"); } catch (_error) {} };
  open.addEventListener("click", ask);
  if (window.navigator.standalone === true || window.matchMedia("(display-mode: standalone)").matches) {
    ask();
    window.location.replace(open.href);
  }
})();
</script>
"#;

/// `v` is the `?v=<static version>` suffix.
pub fn render(v: &str) -> Page {
    let icon = format!("/static/atomicdb/app-180.png{v}");
    let qr = format!("/static/atomicdb/app-qr.svg{v}");
    let body = html(|| {
        view! {
            <div class="app-page">
                <img src=icon width="88" height="88" alt=""/>
                <h1>"AtomicDB on your phone"</h1>
                <a class="app-open app-phone" href=START>"Open the app"</a>
                <p class="app-phone">
                    "To keep it: on an iPhone press Share, then \"Add to Home Screen\". On Android open the browser's menu, then \"Add to Home screen\"."
                </p>
                <img class="app-wide app-qr" src=qr width="232" height="232" alt="QR code of this page"/>
                <p class="app-wide">"Point your phone's camera at the code."</p>
            </div>
        }
    });
    // With the app on for everybody every page has them already.
    let extra_head = if phone_app() == PhoneApp::Everybody { String::new() } else { app_links(v) };
    Page {
        meta: Meta {
            title: "AtomicDB on your phone".into(),
            description: Some("AtomicDB as an app on a phone: the board, the best moves and one bar of buttons.".into()),
            extra_head,
            extra_scripts: SCRIPT.into(),
            ..Default::default()
        },
        main_class: "",
        body,
        scripts: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_link_opens_the_app_and_says_how_to_keep_it() {
        let p = render("?v=1");
        assert!(p.body.contains(&format!("href=\"{START}\"")) && p.body.contains(">Open the app</a>"), "{}", p.body);
        assert!(p.body.contains("src=\"/static/atomicdb/app-qr.svg?v=1\"") && p.body.contains("app-wide app-qr"), "{}", p.body);
        let qr = include_str!("../../../../../atomicdb/static/atomicdb/app-qr.svg");
        assert!(qr.contains("<title>https://belzedar.duckdns.org/atomicdb/app/</title>"));
        assert!(p.meta.extra_head.contains("app.webmanifest?v=1"), "not on the other pages yet");
        assert!(p.meta.extra_scripts.contains("atomicdb-app") && p.meta.extra_scripts.contains("location.replace"));
    }
}
