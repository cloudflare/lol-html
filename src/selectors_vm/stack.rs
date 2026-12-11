use super::SelectorState;
use super::ast::NthChild;
use super::program::AddressRange;
use crate::html::{LocalName, Namespace, Tag};
use crate::memory::{LimitedVec, MemoryLimitExceededError, SharedMemoryLimiter};
use crate::selectors_vm::DenseHashSet;
// use hashbrown for raw entry, switch back to std once it stablizes there
use hashbrown::HashMap;
use hashbrown::hash_map::RawEntryMut;
use std::hash::BuildHasher;

/// Tree-construction classes of an HTML tag name, looked up once per name
/// so that scope checks test a bit instead of comparing against long lists.
/// The first six classes are also counted over the open elements.
mod class {
    pub const LI: u32 = 1 << 0;
    pub const DD_DT: u32 = 1 << 1;
    pub const P: u32 = 1 << 2;
    pub const TABLE_TEMPLATE: u32 = 1 << 3;
    pub const BODY: u32 = 1 << 4;
    pub const FOREIGN: u32 = 1 << 5;
    pub const COUNTED: u32 = (1 << 6) - 1;
    /// "Special" elements of the HTML spec (stop the "any other end tag" walk).
    pub const SPECIAL: u32 = 1 << 6;
    /// Boundaries of the default "has an element in scope".
    pub const BOUNDARY: u32 = 1 << 7;
    pub const HTML: u32 = 1 << 8;
    pub const BUTTON: u32 = 1 << 9;
    pub const OL_UL: u32 = 1 << 10;
    pub const HEADING: u32 = 1 << 11;
    pub const OPTION: u32 = 1 << 12;
    pub const OPTGROUP: u32 = 1 << 13;
    /// Start tags that close a p in button scope.
    pub const CLOSES_P: u32 = 1 << 14;
    /// End tags that need their element in the default scope.
    pub const END_IN_SCOPE: u32 = 1 << 15;
    /// End tags with their own rule, left as they were.
    pub const END_OWN_RULE: u32 = 1 << 16;
    pub const TABLE_INTERNAL: u32 = 1 << 17;
    pub const HEAD_FRAMESET: u32 = 1 << 18;
    /// Special elements the <li>/<dd>/<dt> walk passes over.
    pub const ADDRESS_DIV_P: u32 = 1 << 19;
}

macro_rules! class_entries {
    ($($class:expr => [$($tag:ident),+ $(,)?]);+ $(;)?) => {
        &[$($((Tag::$tag as u64, $class)),+),+]
    };
}

// 9 bits and this multiplier map every classified tag to its own slot
// (checked when the table is built), so a lookup is one load and compare.
const CLASS_TABLE_BITS: u32 = 9;

#[inline]
const fn class_slot(hash: u64) -> usize {
    (hash.wrapping_mul(0xEB4F_D8E1_FDB9_861B) >> (64 - CLASS_TABLE_BITS)) as usize
}

const fn build_class_table(entries: &[(u64, u32)]) -> [(u64, u32); 1 << CLASS_TABLE_BITS] {
    let mut table = [(0u64, 0u32); 1 << CLASS_TABLE_BITS];
    let mut i = 0;
    while i < entries.len() {
        let (hash, class) = entries[i];
        let s = class_slot(hash);
        assert!(
            table[s].0 == 0 || table[s].0 == hash,
            "tag class slot collision"
        );
        table[s] = (hash, table[s].1 | class);
        i += 1;
    }
    table
}

static CLASS_TABLE: [(u64, u32); 1 << CLASS_TABLE_BITS] = build_class_table(class_entries![
    class::LI => [Li];
    class::DD_DT => [Dd, Dt];
    class::P => [P];
    class::TABLE_TEMPLATE => [Table, Template];
    class::BODY => [Body];
    class::FOREIGN => [Svg, Math];
    class::SPECIAL => [Address, Applet, Area, Article, Aside, Base, Basefont, Bgsound,
        Blockquote, Body, Br, Button, Caption, Center, Col, Colgroup, Dd, Details, Dir, Div,
        Dl, Dt, Embed, Fieldset, Figcaption, Figure, Footer, Form, Frame, Frameset, H1, H2,
        H3, H4, H5, H6, Head, Header, Hgroup, Hr, Iframe, Img, Input, Keygen, Li, Link,
        Listing, Main, Marquee, Menu, Meta, Nav, Noembed, Noframes, Noscript, Object, Ol, P,
        Param, Plaintext, Pre, Script, Search, Section, Select, Source, Style, Summary, Table,
        Tbody, Td, Template, Textarea, Tfoot, Th, Thead, Title, Tr, Track, Ul, Wbr, Xmp, Mi,
        Mo, Mn, Ms, Mtext, ForeignObject, Desc];
    class::BOUNDARY => [Applet, Caption, Table, Td, Th, Marquee, Object, Template, Mi, Mo,
        Mn, Ms, Mtext, ForeignObject, Desc];
    class::HTML => [Html];
    class::BUTTON => [Button];
    class::OL_UL => [Ol, Ul];
    class::HEADING => [H1, H2, H3, H4, H5, H6];
    class::OPTION => [Option];
    class::OPTGROUP => [Optgroup];
    class::CLOSES_P => [Li, Dd, Dt, H1, H2, H3, H4, H5, H6, Address, Article, Aside,
        Blockquote, Center, Details, Dialog, Dir, Div, Dl, Fieldset, Figcaption, Figure,
        Footer, Header, Hgroup, Main, Menu, Nav, Ol, P, Search, Section, Summary, Ul, Pre,
        Listing, Form, Plaintext, Hr, Xmp];
    class::END_IN_SCOPE => [A, B, Big, Code, Em, Font, I, Nobr, S, Small, Strike, Strong, Tt,
        U, Address, Article, Aside, Blockquote, Button, Center, Details, Dialog, Dir, Div, Dl,
        Fieldset, Figcaption, Figure, Footer, Header, Hgroup, Listing, Main, Menu, Nav, Ol,
        Pre, Search, Section, Summary, Ul, Dd, Dt, H1, H2, H3, H4, H5, H6, Applet, Marquee,
        Object];
    class::END_OWN_RULE => [P, Li, Form, Template, Body, Html, Br, Head, Caption, Colgroup,
        Tbody, Td, Tfoot, Th, Thead, Tr, Table];
    class::TABLE_INTERNAL => [Caption, Colgroup, Tbody, Td, Tfoot, Th, Thead, Tr];
    class::HEAD_FRAMESET => [Head, Frameset];
    class::ADDRESS_DIV_P => [Address, Div, P];
]);

#[inline]
pub(crate) fn tag_class(name: &LocalName<'_>) -> u32 {
    let hash = name.tag_hash();
    let (key, class) = CLASS_TABLE[class_slot(hash)];
    if key == hash { class } else { 0 }
}

/// Scope walks look at most this many open elements. Chromium stops nesting
/// at the same depth (kMaximumHTMLParserDOMTreeDepth), so deeper documents
/// already differ from any browser tree; the bound keeps every start and end
/// tag O(1) instead of O(depth) on hostile input.
const MAX_SCOPE_WALK: usize = 512;

#[inline]
fn is_void_element(local_name: &LocalName<'_>, enable_esi_tags: bool) -> bool {
    // NOTE: fast path for the most commonly used elements
    if tag_is_one_of!(*local_name, [Div, A, Span, Li]) {
        return false;
    }

    if tag_is_one_of!(
        *local_name,
        [
            Area, Base, Basefont, Bgsound, Br, Col, Embed, Frame, Hr, Image, Img, Input, Keygen,
            Link, Meta, Param, Source, Track, Wbr
        ]
    ) {
        return true;
    }

    if enable_esi_tags && let LocalName::Bytes(bytes) = local_name {
        // https://www.w3.org/TR/esi-lang/
        if &**bytes == b"esi:include" || &**bytes == b"esi:comment" {
            return true;
        }
    }

    false
}

pub(crate) trait ElementData: 'static {
    fn matched_ids_mut(&mut self) -> &mut DenseHashSet;
    fn new() -> Self;
}

pub(crate) enum StackDirective {
    Push,
    PushIfNotSelfClosing,
    PopImmediately,
}

#[derive(Default)]
pub(crate) struct ChildCounter {
    cumulative: i32,
}

impl ChildCounter {
    #[inline]
    #[must_use]
    pub const fn new_and_inc() -> Self {
        Self { cumulative: 1 }
    }

    #[inline]
    pub fn inc(&mut self) {
        self.cumulative += 1;
    }

    #[inline]
    #[must_use]
    pub const fn is_nth(&self, nth: NthChild) -> bool {
        nth.has_index(self.cumulative)
    }
}

struct CounterItem {
    /// The counter at this index
    pub counter: ChildCounter,
    /// The index of this counter in the stack
    pub index: usize,
}

struct CounterList {
    items: Vec<CounterItem>,
    // we always have at least one item, an empty list shouldn't exist in the map
    current: CounterItem,
}

impl CounterList {
    pub const fn new(start: usize) -> Self {
        Self {
            items: Vec::new(),
            current: CounterItem {
                counter: ChildCounter::new_and_inc(),
                index: start,
            },
        }
    }
}

/// A more efficient counter that only requires one owned local name to track counters across multiple stack frames
pub(crate) struct TypedChildCounterMap(HashMap<LocalName<'static>, CounterList>);

impl TypedChildCounterMap {
    #[must_use]
    #[inline]
    pub(crate) fn new() -> Self {
        Self(HashMap::new())
    }

    fn hash_name(&self, name: &LocalName<'_>) -> u64 {
        self.0.hasher().hash_one(name)
    }

    /// Adds a seen child to the map. The index is the level of the item
    pub fn add_child(&mut self, name: &LocalName<'_>, index: usize) {
        let hash = self.hash_name(name);
        let entry = self.0.raw_entry_mut().from_hash(hash, |n| name == n);
        match entry {
            RawEntryMut::Vacant(vacant) => {
                vacant.insert_hashed_nocheck(
                    hash,
                    name.clone().into_owned(), // the hash won't change just because we've got ownership
                    CounterList::new(index),
                );
            }
            RawEntryMut::Occupied(mut occupied) => {
                let CounterList { items, current } = occupied.get_mut();
                if current.index == index {
                    current.counter.inc();
                } else {
                    let counter = ChildCounter::new_and_inc();
                    let old = std::mem::replace(current, CounterItem { counter, index });
                    items.push(old);
                }
            }
        }
    }

    #[inline]
    pub fn pop_to(&mut self, index: usize) {
        self.0.retain(|_, v| {
            while v.current.index > index {
                match v.items.pop() {
                    Some(next) => {
                        v.current = next;
                    }
                    None => return false,
                }
            }
            true
        });
    }

    #[inline]
    pub fn get<'a, 'i>(&'a self, name: &LocalName<'i>, index: usize) -> Option<&'i ChildCounter>
    where
        'a: 'i,
    {
        match self.0.get(name) {
            Some(CounterList {
                current:
                    CounterItem {
                        counter,
                        index: current_index,
                    },
                ..
            }) if *current_index == index => Some(counter),
            _ => None,
        }
    }
}

pub(crate) struct StackItem<'i, E: ElementData> {
    pub local_name: LocalName<'i>,
    pub element_data: E,
    pub jumps: Vec<AddressRange>,
    pub hereditary_jumps: Vec<AddressRange>,
    pub child_counter: ChildCounter,
    pub stack_directive: StackDirective,
}

impl<'i, E: ElementData> StackItem<'i, E> {
    #[inline]
    #[must_use]
    pub fn new(local_name: LocalName<'i>) -> Self {
        StackItem {
            local_name,
            element_data: E::new(),
            jumps: Vec::default(),
            hereditary_jumps: Vec::default(),
            child_counter: Default::default(),
            stack_directive: StackDirective::Push,
        }
    }

    #[inline]
    pub fn into_owned(self) -> StackItem<'static, E> {
        StackItem {
            local_name: self.local_name.into_owned(),
            element_data: self.element_data,
            jumps: self.jumps,
            hereditary_jumps: self.hereditary_jumps,
            child_counter: self.child_counter,
            stack_directive: self.stack_directive,
        }
    }
}

pub(crate) struct Stack<E: ElementData> {
    /// A counter for root elements
    root_child_counter: ChildCounter,
    /// A typed counter for all elements on all frames. This is optional to indicate if types are actually being counted.
    typed_child_counters: Option<TypedChildCounterMap>,
    items: LimitedVec<StackItem<'static, E>>,
    /// Per-name open-item counts so `pop_up_to` can reject a stray end tag in O(1).
    open_name_counts: HashMap<LocalName<'static>, usize>,
    /// Open elements per counted tag class (`class::COUNTED`).
    class_counts: [u32; 6],
    /// `tag_class` of each open item, parallel to `items`.
    classes: Vec<u32>,
    /// Distinct hereditary-jump ranges from open items, with the shallowest depth that introduced each.
    active_hereditary_jumps: Vec<(AddressRange, usize)>,
}

impl<E: ElementData> Stack<E> {
    #[must_use]
    #[inline]
    pub fn new(memory_limiter: SharedMemoryLimiter, enable_nth_of_type: bool) -> Self {
        Self {
            root_child_counter: Default::default(),
            typed_child_counters: enable_nth_of_type.then(TypedChildCounterMap::new),
            items: LimitedVec::new(memory_limiter),
            open_name_counts: HashMap::new(),
            class_counts: [0; 6],
            classes: Vec::new(),
            active_hereditary_jumps: Vec::new(),
        }
    }

    /// Adds a child to child counters. Called before pushing the element to the stack.
    pub fn add_child(&mut self, name: &LocalName<'_>) {
        match self.items.last_mut() {
            Some(last) => &mut last.child_counter,
            None => &mut self.root_child_counter,
        }
        .inc();

        if let Some(counters) = &mut self.typed_child_counters {
            counters.add_child(name, self.items.len());
        }
    }

    #[must_use]
    pub fn build_state<'a, 'i>(&'a self, name: &LocalName<'i>) -> SelectorState<'i>
    where
        'a: 'i, // 'a outlives 'i, required to downcast 'a lifetimes into 'i
    {
        let cumulative = self
            .items
            .last()
            .map_or(&self.root_child_counter, |last| &last.child_counter);
        SelectorState {
            cumulative,
            typed: self
                .typed_child_counters
                .as_ref()
                .and_then(|f| f.get(name, self.items.len())),
        }
    }

    #[inline]
    fn is_open(&self, counted: u32) -> bool {
        self.class_counts[counted.trailing_zeros() as usize] != 0
    }

    /// Start tags that the "in body" insertion mode drops ("parse error;
    /// ignore the token"): the browser creates no element, so the tag must
    /// neither be a child nor a parent of anything that follows.
    #[must_use]
    pub fn is_ignored_in_body(&self, c: u32, ns: Namespace) -> bool {
        if ns != Namespace::Html {
            return false;
        }
        if c & class::TABLE_INTERNAL != 0 {
            !self.is_open(class::TABLE_TEMPLATE)
        } else if c & class::HEAD_FRAMESET != 0 {
            self.is_open(class::BODY)
        } else {
            false
        }
    }

    #[inline]
    #[must_use]
    pub fn get_stack_directive(
        item: &StackItem<'_, E>,
        ns: Namespace,
        enable_esi_tags: bool,
    ) -> StackDirective {
        if ns == Namespace::Html {
            if is_void_element(&item.local_name, enable_esi_tags) {
                StackDirective::PopImmediately
            } else {
                StackDirective::Push
            }
        } else {
            StackDirective::PushIfNotSelfClosing
        }
    }

    /// Browser "has an element in scope" for block, heading and formatting
    /// end tags, and the "any other end tag" stop at special elements: the
    /// end tag does nothing when such a boundary is open above the match.
    /// </p> uses button scope and </li> list item scope.
    fn end_tag_out_of_scope(&self, c: u32, index: usize) -> bool {
        // Foreign content has its own end tag rule and the stack keeps no
        // namespace: leave anything at or inside <svg>/<math> as it was.
        if self.is_open(class::FOREIGN) {
            return false;
        }
        if self.items.len() - index - 1 > MAX_SCOPE_WALK {
            return false;
        }
        let stop = if c & class::END_IN_SCOPE != 0 {
            class::BOUNDARY
        } else if c & class::P != 0 {
            class::BOUNDARY | class::HTML | class::BUTTON
        } else if c & class::LI != 0 {
            class::BOUNDARY | class::HTML | class::OL_UL
        } else if c & class::END_OWN_RULE != 0 {
            return false;
        } else {
            class::SPECIAL
        };
        self.classes[index + 1..].iter().any(|&k| k & stop != 0)
    }

    fn pop_from_index(&mut self, index: usize, popped_element_data_handler: &mut dyn FnMut(E)) {
        if let Some(c) = self.typed_child_counters.as_mut() {
            c.pop_to(index);
        }
        self.active_hereditary_jumps.retain(|(_, d)| *d < index);
        self.uncount_classes_from(index);
        for item in self.items.drain(index..) {
            if let RawEntryMut::Occupied(mut e) = self
                .open_name_counts
                .raw_entry_mut()
                .from_key(&item.local_name)
            {
                *e.get_mut() -= 1;
                if *e.get() == 0 {
                    e.remove();
                }
            }
            popped_element_data_handler(item.element_data);
        }
    }

    #[inline]
    fn uncount_classes_from(&mut self, index: usize) {
        while self.classes.len() > index {
            let mut c = self.classes.pop().unwrap_or_default() & class::COUNTED;
            while c != 0 {
                self.class_counts[c.trailing_zeros() as usize] -= 1;
                c &= c - 1;
            }
        }
    }

    /// Index of the topmost `target` element when it is "in scope" in the
    /// browser sense: no `stop` element sits between it and the top.
    fn in_scope(&self, target: u32, stop: u32) -> Option<usize> {
        for (i, &k) in self.classes.iter().enumerate().rev().take(MAX_SCOPE_WALK) {
            if k & target != 0 {
                return Some(i);
            }
            if k & stop != 0 {
                return None;
            }
        }
        None
    }

    /// Implied end tags a start tag produces in the "in body" insertion
    /// mode: <li> closes an open li, <dd>/<dt> an open dd/dt, block start
    /// tags close a p in button scope, <h1>..<h6> close an open heading,
    /// <option>/<optgroup> close an open option.
    #[inline]
    pub fn close_implied_by_start_tag(
        &mut self,
        local_name: &LocalName<'_>,
        ns: Namespace,
        popped_element_data_handler: &mut dyn FnMut(E),
    ) {
        if ns != Namespace::Html || self.items.is_empty() {
            return;
        }
        // <table> closes p only outside quirks mode, which is not tracked here.
        let c = tag_class(local_name);
        if c & (class::CLOSES_P | class::OPTION | class::OPTGROUP) != 0 {
            self.close_implied_by_class(c, popped_element_data_handler);
        }
    }

    fn close_implied_by_class(&mut self, c: u32, popped_element_data_handler: &mut dyn FnMut(E)) {
        // Foreign content: the stack keeps no namespace, leave it alone.
        if self.is_open(class::FOREIGN) {
            return;
        }
        let list_item = c & (class::LI | class::DD_DT);
        if list_item != 0 && self.is_open(list_item) {
            let mut hit = None;
            for (i, &k) in self.classes.iter().enumerate().rev().take(MAX_SCOPE_WALK) {
                if k & list_item != 0 {
                    hit = Some(i);
                    break;
                }
                if k & (class::SPECIAL | class::ADDRESS_DIV_P) == class::SPECIAL {
                    break;
                }
            }
            if let Some(i) = hit {
                self.pop_from_index(i, popped_element_data_handler);
            }
        }
        if c & class::CLOSES_P != 0 && self.is_open(class::P) {
            let stop = class::BOUNDARY | class::HTML | class::BUTTON;
            if let Some(i) = self.in_scope(class::P, stop) {
                self.pop_from_index(i, popped_element_data_handler);
            }
        }
        let top = if c & class::HEADING != 0 {
            class::HEADING
        } else if c & (class::OPTION | class::OPTGROUP) != 0 {
            class::OPTION
        } else {
            return;
        };
        if self.classes.last().is_some_and(|&k| k & top != 0) {
            let i = self.items.len() - 1;
            self.pop_from_index(i, popped_element_data_handler);
        }
    }

    /// Whether an end tag for the open element at `index`, which is not the
    /// current element, is ignored because something above it is in the way.
    #[inline(never)]
    fn end_tag_blocked(&self, local_name: &LocalName<'_>, index: usize) -> bool {
        let c = tag_class(local_name);
        // Table-internal end tags act only in table scope: they never
        // close anything outside the nearest open table (or template).
        if c & class::TABLE_INTERNAL != 0
            && self.is_open(class::TABLE_TEMPLATE)
            && self.items.len() - index - 1 <= MAX_SCOPE_WALK
            && self.classes[index + 1..]
                .iter()
                .any(|&k| k & class::TABLE_TEMPLATE != 0)
        {
            return true;
        }
        self.end_tag_out_of_scope(c, index)
    }

    pub fn pop_up_to(
        &mut self,
        local_name: LocalName<'_>,
        mut popped_element_data_handler: impl FnMut(E),
    ) {
        if !self.open_name_counts.contains_key(&local_name) {
            return;
        }
        let Some(index) = self
            .items
            .iter()
            .rposition(|item| item.local_name == local_name)
        else {
            return;
        };
        // Closing the current element: nothing above it can be in the way.
        if index + 1 < self.items.len() && self.end_tag_blocked(&local_name, index) {
            return;
        }
        if let Some(c) = self.typed_child_counters.as_mut() {
            c.pop_to(index);
        }
        self.active_hereditary_jumps.retain(|(_, d)| *d < index);
        self.uncount_classes_from(index);
        for item in self.items.drain(index..) {
            if let RawEntryMut::Occupied(mut e) = self
                .open_name_counts
                .raw_entry_mut()
                .from_key(&item.local_name)
            {
                *e.get_mut() -= 1;
                if *e.get() == 0 {
                    e.remove();
                }
            }
            popped_element_data_handler(item.element_data);
        }
    }

    #[inline]
    #[must_use]
    pub fn active_hereditary_jumps(&self) -> &[(AddressRange, usize)] {
        &self.active_hereditary_jumps
    }

    #[inline]
    #[must_use]
    pub fn items(&self) -> &[StackItem<'_, E>] {
        &self.items
    }

    #[inline]
    pub fn current_element_data_mut(&mut self) -> Option<&mut E> {
        self.items.last_mut().map(|i| &mut i.element_data)
    }

    #[cfg(test)]
    pub fn push_item(
        &mut self,
        item: StackItem<'static, E>,
    ) -> Result<(), MemoryLimitExceededError> {
        let class = tag_class(&item.local_name);
        self.push_item_with_class(item, class)
    }

    #[inline]
    pub fn push_item_with_class(
        &mut self,
        item: StackItem<'static, E>,
        class: u32,
    ) -> Result<(), MemoryLimitExceededError> {
        let depth = self.items.len();
        self.items.push(item)?;
        let item = self.items.last().expect("just pushed");
        self.classes.push(class);
        let mut c = class & class::COUNTED;
        while c != 0 {
            self.class_counts[c.trailing_zeros() as usize] += 1;
            c &= c - 1;
        }
        *self
            .open_name_counts
            .entry(item.local_name.clone())
            .or_default() += 1;
        for r in &item.hereditary_jumps {
            if !self.active_hereditary_jumps.iter().any(|(a, _)| a == r) {
                self.active_hereditary_jumps.push((r.clone(), depth));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::SharedMemoryLimiter;
    use crate::selectors_vm::DenseHashSet;
    use encoding_rs::UTF_8;

    #[derive(Default)]
    struct TestElementData(usize);

    impl ElementData for TestElementData {
        fn matched_ids_mut(&mut self) -> &mut DenseHashSet {
            unreachable!();
        }
        fn new() -> Self {
            Self::default()
        }
    }

    fn local_name(name: &'static str) -> LocalName<'static> {
        LocalName::from_str_without_replacements(name, UTF_8).unwrap()
    }

    fn item(name: &'static str, data: usize) -> StackItem<'static, TestElementData> {
        let mut item = StackItem::new(local_name(name));

        item.element_data = TestElementData(data);

        item
    }

    #[test]
    fn tag_classes() {
        let table = tag_class(&local_name("TABLE"));
        assert_eq!(
            table,
            class::TABLE_TEMPLATE | class::SPECIAL | class::BOUNDARY | class::END_OWN_RULE
        );
        assert_ne!(tag_class(&local_name("li")) & class::LI, 0);
        assert_ne!(tag_class(&local_name("div")) & class::CLOSES_P, 0);
        assert_ne!(tag_class(&local_name("math")) & class::FOREIGN, 0);
        assert_eq!(tag_class(&local_name("span")), 0);
        assert_eq!(tag_class(&local_name("my-element")), 0);
    }

    fn active_hj(stack: &Stack<TestElementData>) -> Vec<AddressRange> {
        stack
            .active_hereditary_jumps()
            .iter()
            .map(|(r, _)| r.clone())
            .collect()
    }

    #[test]
    fn active_hereditary_jumps_dedup_and_prune() {
        let mut stack = Stack::new(SharedMemoryLimiter::new(2048), false);

        stack.push_item(item("a", 0)).unwrap();

        let mut b = item("b", 1);
        b.hereditary_jumps.push(0..1);
        stack.push_item(b).unwrap();
        assert_eq!(active_hj(&stack), vec![0..1]);

        let mut c = item("c", 2);
        c.hereditary_jumps.push(0..1);
        c.hereditary_jumps.push(2..4);
        stack.push_item(c).unwrap();
        assert_eq!(active_hj(&stack), vec![0..1, 2..4]);

        stack.push_item(item("d", 3)).unwrap();
        assert_eq!(active_hj(&stack), vec![0..1, 2..4]);

        stack.pop_up_to(local_name("c"), |_| {});
        assert_eq!(active_hj(&stack), vec![0..1]);

        stack.pop_up_to(local_name("a"), |_| {});
        assert!(active_hj(&stack).is_empty());
    }

    #[test]
    fn open_name_counts_track_push_and_drain() {
        let mut stack = Stack::new(SharedMemoryLimiter::new(2048), false);

        stack.push_item(item("a", 0)).unwrap();
        stack.push_item(item("b", 1)).unwrap();
        stack.push_item(item("a", 2)).unwrap();

        stack.pop_up_to(local_name("c"), |_| unreachable!("should not pop"));
        assert_eq!(stack.items().len(), 3);

        let mut popped = Vec::new();
        stack.pop_up_to(local_name("a"), |d| popped.push(d.0));
        assert_eq!(popped, vec![2]);
        assert_eq!(stack.items().len(), 2);

        stack.pop_up_to(local_name("a"), |d| popped.push(d.0));
        assert_eq!(popped, vec![2, 0, 1]);
        assert!(stack.items().is_empty());

        stack.pop_up_to(local_name("a"), |_| unreachable!("stack is empty"));
    }

    #[test]
    fn pop_up_to() {
        macro_rules! assert_pop_result {
            ($up_to:expr, $expected_unmatched:expr, $expected_items:expr) => {{
                let mut stack = Stack::new(SharedMemoryLimiter::new(2048), false);

                stack.push_item(item("html", 0)).unwrap();
                stack.push_item(item("body", 1)).unwrap();
                stack.push_item(item("div", 2)).unwrap();
                stack.push_item(item("div", 3)).unwrap();
                stack.push_item(item("span", 4)).unwrap();

                let mut unmatched = Vec::default();

                stack.pop_up_to(local_name($up_to), |d| {
                    unmatched.push(d.0);
                });

                assert_eq!(unmatched, $expected_unmatched);

                assert_eq!(
                    stack
                        .items()
                        .iter()
                        .map(|i| i.local_name.clone())
                        .collect::<Vec<_>>(),
                    $expected_items
                        .iter()
                        .map(|&i| local_name(i))
                        .collect::<Vec<_>>()
                );
            }};
        }

        assert_pop_result!("span", vec![4], ["html", "body", "div", "div"]);
        assert_pop_result!("div", vec![3, 4], ["html", "body", "div"]);
        assert_pop_result!("body", vec![1, 2, 3, 4], ["html"]);
        assert_pop_result!("html", vec![0, 1, 2, 3, 4], []);

        let empty: Vec<usize> = Vec::default();

        assert_pop_result!("table", empty, ["html", "body", "div", "div", "span"]);
    }

    #[test]
    fn pop_up_to_on_empty_stack() {
        let mut stack = Stack::new(SharedMemoryLimiter::new(2048), false);
        let mut handler_called = false;

        stack.pop_up_to(local_name("div"), |_: TestElementData| {
            handler_called = true;
        });

        assert!(!handler_called);
        assert_eq!(stack.items().len(), 0);
    }
}
