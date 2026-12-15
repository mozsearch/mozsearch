"use strict";

// The tree's WebIDL symbols link to the specs' definitions which they reflect
// (their `spec` binding slots), by WebIDL identity (see
// tools/src/spec_analyze/webidl_specs.rs), and to their MDN pages, as MDN's
// browser-compat-data has them (see tools/src/spec_analyze/bcd.rs and the test
// BCD data in tests/tests/bcd/data.json).

async function menuLinks(path, sym) {
  await TestUtils.loadPath(path);
  const span = frame.contentDocument.querySelector(`span[data-symbols="${sym}"]`);
  ok(span, `${sym} is in ${path}`);
  TestUtils.click(span);
  const menu = frame.contentDocument.querySelector("#context-menu");
  await waitForShown(menu, "Context menu is shown");
  return [...menu.querySelectorAll("a")];
}

add_task(async function test_webidl_spec_and_mdn() {
  const links = await menuLinks("/tests/source/webidl/gadget.webidl", "WEBIDL_Gadget_poke");
  const spec = links.find(a => a.textContent.includes("IDL spec method"));
  ok(spec?.textContent.includes("examplebs Gadget/poke"),
     "The WebIDL method goes to the spec's definition");
  ok(spec?.getAttribute("href").startsWith("/tests/source/specs/example.bs#"),
     "in the spec's source");
  const mdn = links.filter(a => a.textContent.includes("MDN documentation"));
  is(mdn.length, 1, "It has its MDN page, once (the spec's definition has it too)");
  is(mdn[0]?.getAttribute("href"), "https://developer.mozilla.org/docs/Web/API/Gadget/poke",
     "linking it");
});

add_task(async function test_spec_definition_mdn() {
  const links = await menuLinks("/tests/source/specs/source", "SPEC_example_concept@2Dwidget@2Dstate");
  const mdn = links.find(a => a.textContent.includes("MDN documentation"));
  is(mdn?.getAttribute("href"), "https://developer.mozilla.org/docs/Web/CSS/widget-state",
     "A spec's definition links to its MDN page");
});

// A WebIDL method's spec definition's steps (ex: "The {{Gadget/poke()}}
// method steps are to ...", see `spec_tokenizer::idl_steps`) are an
// algorithm, which its context menu shows beside the code citing it.
add_task(async function test_webidl_method_steps() {
  const links = await menuLinks("/tests/source/webidl/gadget.webidl", "WEBIDL_Gadget_poke");
  const beside = links.find(a => a.textContent.includes("beside the code citing it"));
  is(beside?.getAttribute("href"), "/tests/algorithm/SPEC_examplebs_dom@2Dgadget@2Dpoke",
     "The WebIDL method's spec steps can be shown beside the code citing them");
  await TestUtils.loadPath("/tests/algorithm/SPEC_examplebs_dom@2Dgadget@2Dpoke");
  ok(frame.contentDocument.body.textContent.includes("method steps are to"),
     "which shows the method's steps");
});

// The steps' view has the WebIDL members reflecting the spec's definition (by
// WebIDL identity: the ReSpec fixture tests/tests/files/specs/bindings/
// defines BindingTest.method1, whose C++ implementation the test tree has),
// each followed by its C++ implementations.
add_task(async function test_webidl_implementations() {
  await TestUtils.loadPath("/tests/algorithm/SPEC_bindingtest_dom@2Dbindingtest@2Dmethod1");
  const cards = [...frame.contentDocument.querySelectorAll(".sp-citation")];
  const webidl = cards.find(c => c.querySelector(".sp-citation-fn")?.textContent === "BindingTest::method1");
  is(webidl?.querySelector(".sp-citation-note")?.textContent, "WebIDL",
     "The WebIDL member reflecting the definition is beside its steps");
  const impl = cards[cards.indexOf(webidl) + 1];
  is(impl?.querySelector(".sp-citation-note")?.textContent,
     "C++ implementation of the WebIDL BindingTest::method1",
     "followed by its C++ implementation");
  ok(impl?.querySelector(".sp-citation-rows")?.textContent.includes("Method1"),
     "with its code, as its source listing's rows");
});

// A WebIDL member's C++ implementation goes to the spec definition the WebIDL
// member reflects, in its spec's rendered view, and the definition goes to
// the implementation (asuth, 2026-12-15: from the File System Standard's
// `getFile()` to `mozilla::dom::FileSystemFileHandle::GetFile`, and back; see
// crossref's `add_spec_implementations`).
add_task(async function test_impl_spec_definition() {
  await TestUtils.loadPath("/tests/source/webidl/bindings/src/BindingTest.h");
  const span = [...frame.contentDocument.querySelectorAll("span[data-symbols]")]
    .find(span => span.textContent === "Method1");
  ok(span, "The C++ implementation of BindingTest.method1 is in its header");
  TestUtils.click(span);
  const menu = frame.contentDocument.querySelector("#context-menu");
  await waitForShown(menu, "Context menu is shown");
  const spec = menu.querySelector("a.contextmenu-spec-definition");
  ok(spec?.textContent.includes("Go to spec definition of bindingtest BindingTest/method1()"),
     "Its menu goes to the spec's definition its WebIDL member reflects");
  is(spec?.getAttribute("href"), "/tests/rendered/specs/bindings/index.html/anchor/dom-bindingtest-method1",
     "in the spec's rendered view, by its anchor");
  await TestUtils.loadPath(spec.getAttribute("href"));
  is(frame.contentWindow.location.pathname, "/tests/rendered/specs/bindings/index.html",
     "which goes to the rendered spec");
  is(frame.contentWindow.location.hash, "#dom-bindingtest-method1", "at the definition");
});

add_task(async function test_spec_definition_impl() {
  await TestUtils.loadPath("/tests/rendered/specs/bindings/index.html");
  const method1 = frame.contentDocument.querySelector('[data-symbols*="SPEC_bindingtest_dom@2Dbindingtest@2Dmethod1"]');
  ok(method1, "The rendered spec has BindingTest.method1()'s definition or a link to it");
  TestUtils.click(method1);
  const menu = frame.contentDocument.querySelector("#context-menu");
  await waitForShown(menu, "Context menu is shown");
  const impls = [...menu.querySelectorAll("a.contextmenu-spec-impl")];
  is(impls.length, 1, "Its menu goes to its one implementation");
  ok(impls[0]?.textContent.includes("Go to C++ implementation mozilla::dom::BindingTest::Method1"),
     "the C++ implementation of the WebIDL member reflecting it (in the same tree, unnamed)");
  is(impls[0]?.getAttribute("href"), "/tests/source/webidl/bindings/src/BindingTest.h#9",
     "at its definition");
});

// A WebIDL member whose spec definition is ambiguous (ex: a constructor with
// overloads, each defined with its own id) has a search of the candidates,
// rather than a jump to one (asuth, 2026-12-15).
add_task(async function test_spec_candidates_search() {
  const links = await menuLinks("/tests/source/webidl/BindingTest.webidl",
                                "WEBIDL_BindingTest_constructor");
  ok(!links.some(a => a.textContent.includes("IDL spec")),
     "The constructor with two definitions in the spec has no jump to one");
  const search = links.find(a => a.textContent.includes("Search for spec definitions of BindingTest::constructor"));
  ok(search, "but a search of them");
  const href = decodeURIComponent(search?.getAttribute("href") || "");
  ok(href.includes("SPEC_bindingtest_dom@2Dbindingtest@2Dconstructor,") &&
     href.includes("SPEC_bindingtest_dom@2Dbindingtest@2Dconstructor@21overload@2D1"),
     `for both (${href})`);
});
