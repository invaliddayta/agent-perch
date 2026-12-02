//! A tiny virtual DOM: views build [`VNode`] trees every render, [`patch`] updates the real DOM
//! in place (keyed and positional children, attributes, `value`/`checked` properties, event
//! listeners whose handlers are swapped without re-registering, raw HTML, and elements whose
//! children are owned by imperative code such as the terminal canvas).

use super::util::doc;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{
    Element, Event, EventTarget, HtmlInputElement, HtmlSelectElement, HtmlTextAreaElement, Node,
};

pub type Handler = Rc<dyn Fn(&Event)>;
pub type ElHook = Rc<dyn Fn(&Element)>;

const SVG_NS: &str = "http://www.w3.org/2000/svg";

pub enum VNode {
    El(Box<El>),
    Text(String),
    /// A placeholder that keeps positions stable (`{cond && <x/>}` in JSX).
    Empty,
}

#[derive(Default)]
pub struct El {
    pub tag: &'static str,
    pub key: Option<String>,
    pub attrs: Vec<(&'static str, String)>,
    pub value: Option<String>,
    pub checked: Option<bool>,
    pub events: Vec<(&'static str, Handler, bool)>,
    pub children: Vec<VNode>,
    pub html: Option<Rc<str>>,
    /// Children are managed by imperative code (canvas terminal, 3D viewer).
    pub keep: bool,
    pub on_mount: Option<ElHook>,
    pub on_unmount: Option<Rc<dyn Fn()>>,
    /// Runs after every render that keeps this element (like a layout effect).
    pub after: Option<ElHook>,
}

pub fn h(tag: &'static str) -> El {
    El {
        tag,
        ..Default::default()
    }
}

pub fn text(s: impl Into<String>) -> VNode {
    VNode::Text(s.into())
}

impl From<El> for VNode {
    fn from(e: El) -> VNode {
        VNode::El(Box::new(e))
    }
}
impl From<String> for VNode {
    fn from(s: String) -> VNode {
        VNode::Text(s)
    }
}
impl From<&str> for VNode {
    fn from(s: &str) -> VNode {
        VNode::Text(s.to_string())
    }
}
impl From<&String> for VNode {
    fn from(s: &String) -> VNode {
        VNode::Text(s.clone())
    }
}
impl<T: Into<VNode>> From<Option<T>> for VNode {
    fn from(o: Option<T>) -> VNode {
        o.map(Into::into).unwrap_or(VNode::Empty)
    }
}

/// Renders `n` only when `cond` holds, keeping its position otherwise.
pub fn when(cond: bool, n: impl FnOnce() -> VNode) -> VNode {
    if cond { n() } else { VNode::Empty }
}

impl El {
    pub fn key(mut self, k: impl Into<String>) -> Self {
        self.key = Some(k.into());
        self
    }
    pub fn attr(mut self, k: &'static str, v: impl Into<String>) -> Self {
        self.attrs.push((k, v.into()));
        self
    }
    pub fn attr_if(self, cond: bool, k: &'static str, v: impl Into<String>) -> Self {
        if cond { self.attr(k, v) } else { self }
    }
    pub fn class(self, c: impl Into<String>) -> Self {
        let c: String = c.into();
        let c = c.split_whitespace().collect::<Vec<_>>().join(" ");
        self.attr("class", c)
    }
    pub fn style(self, s: impl Into<String>) -> Self {
        self.attr("style", s)
    }
    pub fn id(self, s: impl Into<String>) -> Self {
        self.attr("id", s)
    }
    pub fn title(self, s: impl Into<String>) -> Self {
        self.attr("title", s)
    }
    pub fn href(self, s: impl Into<String>) -> Self {
        self.attr("href", s)
    }
    pub fn typ(self, s: &'static str) -> Self {
        self.attr("type", s)
    }
    pub fn disabled(self, d: bool) -> Self {
        self.attr_if(d, "disabled", "")
    }
    pub fn readonly(self, r: bool) -> Self {
        self.attr_if(r, "readonly", "")
    }
    pub fn value(mut self, v: impl Into<String>) -> Self {
        self.value = Some(v.into());
        self
    }
    pub fn checked(mut self, c: bool) -> Self {
        self.checked = Some(c);
        self
    }
    pub fn html(mut self, h: Rc<str>) -> Self {
        self.html = Some(h);
        self
    }
    pub fn keep(mut self) -> Self {
        self.keep = true;
        self
    }
    /// An event handler; the page re-renders after it ran.
    pub fn on(mut self, ev: &'static str, f: impl Fn(&Event) + 'static) -> Self {
        self.events.push((ev, Rc::new(f), false));
        self
    }
    /// An event handler that does not re-render (scroll positions, focus bookkeeping).
    pub fn on_quiet(mut self, ev: &'static str, f: impl Fn(&Event) + 'static) -> Self {
        self.events.push((ev, Rc::new(f), true));
        self
    }
    pub fn click(self, f: impl Fn(&Event) + 'static) -> Self {
        self.on("click", f)
    }
    pub fn mounted(mut self, f: impl Fn(&Element) + 'static) -> Self {
        self.on_mount = Some(Rc::new(f));
        self
    }
    pub fn unmounted(mut self, f: impl Fn() + 'static) -> Self {
        self.on_unmount = Some(Rc::new(f));
        self
    }
    pub fn after(mut self, f: impl Fn(&Element) + 'static) -> Self {
        self.after = Some(Rc::new(f));
        self
    }
    pub fn child<C: Into<VNode>>(mut self, c: C) -> Self {
        self.children.push(c.into());
        self
    }
    pub fn kids<I: IntoIterator<Item = V>, V: Into<VNode>>(mut self, it: I) -> Self {
        self.children.extend(it.into_iter().map(Into::into));
        self
    }
    pub fn txt(self, s: impl Into<String>) -> Self {
        self.child(VNode::Text(s.into()))
    }
}

// ------------------------------------------------------------------ render scheduling

thread_local! {
    static RENDERING: Cell<bool> = const { Cell::new(false) };
    static SCHEDULED: Cell<bool> = const { Cell::new(false) };
    static RENDER_FN: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    static HOOKS: RefCell<Vec<Box<dyn FnOnce()>>> = const { RefCell::new(Vec::new()) };
}

pub fn set_render_fn(f: impl Fn() + 'static) {
    RENDER_FN.with(|r| *r.borrow_mut() = Some(Rc::new(f)));
}

/// Re-render on the next microtask (batched, like Preact's setState).
pub fn request_render() {
    if SCHEDULED.with(|s| s.replace(true)) {
        return;
    }
    wasm_bindgen_futures::spawn_local(async {
        SCHEDULED.with(|s| s.set(false));
        if let Some(f) = RENDER_FN.with(|r| r.borrow().clone()) {
            f();
        }
    });
}

fn queue_hook(f: impl FnOnce() + 'static) {
    HOOKS.with(|h| h.borrow_mut().push(Box::new(f)));
}

/// Mount/after/unmount hooks queued by the last patch.
pub fn run_hooks() {
    loop {
        let hooks = HOOKS.with(|h| std::mem::take(&mut *h.borrow_mut()));
        if hooks.is_empty() {
            break;
        }
        for f in hooks {
            f();
        }
    }
}

// ------------------------------------------------------------------ mounted tree

struct Listener {
    name: &'static str,
    slot: Rc<RefCell<(Handler, bool)>>,
    target: EventTarget,
    closure: Closure<dyn FnMut(Event)>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self
            .target
            .remove_event_listener_with_callback(self.name, self.closure.as_ref().unchecked_ref());
    }
}

fn listener(target: &EventTarget, name: &'static str, h: Handler, quiet: bool) -> Listener {
    let slot = Rc::new(RefCell::new((h, quiet)));
    let s2 = slot.clone();
    let closure = Closure::<dyn FnMut(Event)>::new(move |e: Event| {
        let (h, quiet) = s2.borrow().clone();
        if RENDERING.with(Cell::get) {
            // A DOM change during patching fired this (blur of a removed input): run it after.
            queue_hook(move || {
                h(&e);
                if !quiet {
                    request_render();
                }
            });
            return;
        }
        h(&e);
        if !quiet {
            request_render();
        }
    });
    let _ = target.add_event_listener_with_callback(name, closure.as_ref().unchecked_ref());
    Listener {
        name,
        slot,
        target: target.clone(),
        closure,
    }
}

pub struct Mounted {
    node: Node,
    kind: Kind,
}

enum Kind {
    Text(String),
    Empty,
    El(Box<MEl>),
}

struct MEl {
    tag: &'static str,
    key: Option<String>,
    attrs: Vec<(&'static str, String)>,
    listeners: Vec<Listener>,
    children: Vec<Mounted>,
    html: Option<Rc<str>>,
    keep: bool,
    on_unmount: Option<Rc<dyn Fn()>>,
}

impl Drop for MEl {
    fn drop(&mut self) {
        if let Some(f) = self.on_unmount.take() {
            queue_hook(move || f());
        }
    }
}

/// Children of `parent` are SVG elements.
fn in_svg(parent: &Node) -> bool {
    parent.dyn_ref::<Element>().is_some_and(|e| {
        e.namespace_uri().as_deref() == Some(SVG_NS) && e.tag_name() != "foreignObject"
    })
}

fn same(m: &Mounted, v: &VNode) -> bool {
    match (&m.kind, v) {
        (Kind::Text(_), VNode::Text(_)) | (Kind::Empty, VNode::Empty) => true,
        (Kind::El(a), VNode::El(b)) => a.tag == b.tag && a.key == b.key,
        _ => false,
    }
}

fn set_value(el: &Element, v: &str) {
    if let Some(i) = el.dyn_ref::<HtmlInputElement>() {
        if i.value() != v {
            i.set_value(v);
        }
    } else if let Some(t) = el.dyn_ref::<HtmlTextAreaElement>() {
        if t.value() != v {
            t.set_value(v);
        }
    } else if let Some(s) = el.dyn_ref::<HtmlSelectElement>()
        && s.value() != v
    {
        s.set_value(v);
    }
}

fn create(v: VNode, svg: bool) -> Mounted {
    let d = doc();
    match v {
        VNode::Text(t) => Mounted {
            node: d.create_text_node(&t).into(),
            kind: Kind::Text(t),
        },
        VNode::Empty => Mounted {
            node: d.create_comment("").into(),
            kind: Kind::Empty,
        },
        VNode::El(e) => {
            let e = *e;
            let svg = svg || e.tag == "svg";
            let el: Element = if svg {
                d.create_element_ns(Some(SVG_NS), e.tag)
            } else {
                d.create_element(e.tag)
            }
            .expect("create element");
            for (k, v) in &e.attrs {
                let _ = el.set_attribute(k, v);
            }
            let target: &EventTarget = el.as_ref();
            let listeners = e
                .events
                .into_iter()
                .map(|(n, h, q)| listener(target, n, h, q))
                .collect();
            let mut children = Vec::new();
            if let Some(html) = &e.html {
                el.set_inner_html(html);
            } else if !e.keep {
                let child_svg = svg && e.tag != "foreignObject";
                for c in e.children {
                    let m = create(c, child_svg);
                    let _ = el.append_child(&m.node);
                    children.push(m);
                }
            }
            if let Some(v) = &e.value {
                set_value(&el, v);
            }
            if let Some(c) = e.checked
                && let Some(i) = el.dyn_ref::<HtmlInputElement>()
            {
                i.set_checked(c);
            }
            if let Some(f) = e.on_mount {
                let el2 = el.clone();
                queue_hook(move || f(&el2));
            }
            if let Some(f) = e.after {
                let el2 = el.clone();
                queue_hook(move || f(&el2));
            }
            Mounted {
                node: el.into(),
                kind: Kind::El(Box::new(MEl {
                    tag: e.tag,
                    key: e.key,
                    attrs: e.attrs,
                    listeners,
                    children,
                    html: e.html,
                    keep: e.keep,
                    on_unmount: e.on_unmount,
                })),
            }
        }
    }
}

/// Update `m` to `v` (same type and key), or replace it.
fn patch(m: &mut Mounted, v: VNode, parent: &Node) {
    if !same(m, &v) {
        let n = create(v, in_svg(parent));
        let _ = parent.replace_child(&n.node, &m.node);
        *m = n;
        return;
    }
    match (&mut m.kind, v) {
        (Kind::Text(old), VNode::Text(t)) => {
            if *old != t {
                m.node.set_text_content(Some(&t));
                *old = t;
            }
        }
        (Kind::El(me), VNode::El(e)) => {
            let e = *e;
            let el: &Element = m.node.unchecked_ref();
            // attributes
            for (k, v) in &e.attrs {
                if !me.attrs.iter().any(|(ok, ov)| ok == k && ov == v) {
                    let _ = el.set_attribute(k, v);
                }
            }
            for (k, _) in &me.attrs {
                if !e.attrs.iter().any(|(nk, _)| nk == k) {
                    let _ = el.remove_attribute(k);
                }
            }
            me.attrs = e.attrs;
            // listeners: swap handlers in place
            let mut keep_l: Vec<Listener> = Vec::new();
            let mut old_l = std::mem::take(&mut me.listeners);
            for (n, hd, q) in e.events {
                if let Some(i) = old_l.iter().position(|l| l.name == n) {
                    let l = old_l.swap_remove(i);
                    *l.slot.borrow_mut() = (hd, q);
                    keep_l.push(l);
                } else {
                    keep_l.push(listener(el.as_ref(), n, hd, q));
                }
            }
            drop(old_l);
            me.listeners = keep_l;
            // content
            if let Some(html) = e.html {
                if me.html.as_deref() != Some(&*html) {
                    el.set_inner_html(&html);
                    me.html = Some(html);
                }
                me.children.clear();
            } else if !e.keep {
                if me.html.take().is_some() {
                    el.set_inner_html("");
                }
                patch_children(&m.node, &mut me.children, e.children);
            }
            me.keep = e.keep;
            if let Some(v) = &e.value {
                set_value(el, v);
            }
            if let Some(c) = e.checked
                && let Some(i) = el.dyn_ref::<HtmlInputElement>()
                && i.checked() != c
            {
                i.set_checked(c);
            }
            me.on_unmount = e.on_unmount;
            if let Some(f) = e.after {
                let el2 = el.clone();
                queue_hook(move || f(&el2));
            }
        }
        _ => {}
    }
}

fn patch_children(parent: &Node, old: &mut Vec<Mounted>, new: Vec<VNode>) {
    let mut olds: Vec<Option<Mounted>> = std::mem::take(old).into_iter().map(Some).collect();
    let mut out: Vec<Mounted> = Vec::with_capacity(new.len());
    let svg = in_svg(parent);
    for (i, v) in new.into_iter().enumerate() {
        let key = match &v {
            VNode::El(e) => e.key.as_deref(),
            _ => None,
        };
        let found = match key {
            Some(k) => olds.iter().position(|o| {
                o.as_ref().is_some_and(|m| {
                    matches!(&m.kind, Kind::El(e) if e.key.as_deref() == Some(k)) && same(m, &v)
                })
            }),
            None => (i < olds.len()
                && olds[i].as_ref().is_some_and(|m| {
                    same(m, &v) && !matches!(&m.kind, Kind::El(e) if e.key.is_some())
                }))
            .then_some(i),
        };
        match found.and_then(|j| olds[j].take()) {
            Some(mut m) => {
                patch(&mut m, v, parent);
                out.push(m);
            }
            None => out.push(create(v, svg)),
        }
    }
    for m in olds.into_iter().flatten() {
        let _ = parent.remove_child(&m.node);
    }
    let nodes = parent.child_nodes();
    for (i, m) in out.iter().enumerate() {
        let cur = nodes.item(i as u32);
        if !m.node.is_same_node(cur.as_ref()) {
            let _ = parent.insert_before(&m.node, cur.as_ref());
        }
    }
    *old = out;
}

/// The page root: patches `container`'s single child.
pub struct Root {
    container: Node,
    tree: Option<Mounted>,
}

impl Root {
    pub fn new(container: Element) -> Root {
        container.set_inner_html("");
        Root {
            container: container.into(),
            tree: None,
        }
    }
    pub fn render(&mut self, v: VNode) {
        RENDERING.with(|r| r.set(true));
        match self.tree.as_mut() {
            Some(m) => patch(m, v, &self.container),
            None => {
                let m = create(v, false);
                let _ = self.container.append_child(&m.node);
                self.tree = Some(m);
            }
        }
        RENDERING.with(|r| r.set(false));
        run_hooks();
    }
}
