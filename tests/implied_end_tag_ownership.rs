use lol_html::html_content::{Element, EndTag};
use lol_html::{RewriteStrSettings, element, rewrite_str};
use std::cell::RefCell;
use std::rc::Rc;

#[test]
fn end_tag_handler_runs_only_for_the_element_the_end_tag_closes() {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let log = seen.clone();
    let out = rewrite_str(
        "<div><p>a</div><p>b</p>",
        RewriteStrSettings::new().append_element_content_handler(element!(
            "div, p",
            move |el: &mut Element<'_, '_>| {
                let log = log.clone();
                let me = el.tag_name();
                el.on_end_tag(Box::new(move |end: &mut EndTag<'_>| {
                    log.borrow_mut().push(format!("{me}:{}", end.name()));
                    Ok(())
                }))?;
                Ok(())
            }
        )),
    )
    .unwrap();
    assert_eq!(out, "<div><p>a</div><p>b</p>");
    assert_eq!(*seen.borrow(), ["div:div", "p:p"]);
}

fn rewrite_li(html: &str, f: fn(&mut Element<'_, '_>)) -> String {
    rewrite_str(
        html,
        RewriteStrSettings::new().append_element_content_handler(element!(
            "li",
            move |el: &mut Element<'_, '_>| {
                f(el);
                Ok(())
            }
        )),
    )
    .unwrap()
}

#[test]
fn rewriting_an_implicitly_closed_element_leaves_the_ancestor_end_tag_alone() {
    let rename = |el: &mut Element<'_, '_>| el.set_tag_name("div").unwrap();
    assert_eq!(
        rewrite_li("<ul><li>one</ul>after", rename),
        "<ul><div>one</ul>after"
    );
    assert_eq!(
        rewrite_li("<ul><li>one</ul>after", |el| el.remove_and_keep_content()),
        "<ul>one</ul>after"
    );
}
