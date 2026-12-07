/**
 * The "wut" diagram (`wut:` queries, a prototype; see the tools' cmd_wut.rs):
 * what sends a family of events (ex: an observer topic and the others the
 * files sending it send) on each platform, and what receives them, laid out
 * with graph-clusters.js's clusters:
 *
 * - The senders are in a box for each set of platforms whose builds have
 *   their files (their "lanes": ex: Windows', for netwerk/system/win32/;
 *   "Linux + Android", for netwerk/system/netlink/; "All platforms", for
 *   nsIOService), in the same order everywhere, collapsed to a summary (which
 *   classes, which events), whose toggle opens it to show how they call one
 *   another.
 * - The events are stations, each with its line's color (and, past the
 *   palette's first three, whose colors are only told apart from their
 *   neighbors', a dash pattern too), which every edge on the way to it, or
 *   from it, is drawn in: an edge carrying several events is their lines side
 *   by side, as a subway map's.
 * - The receivers are by their subsystems, collapsed too, with their
 *   platforms noted if they're platform-specific; and so are the users of
 *   the events' values (ex: a blob URL's, as an image's `src`), between their
 *   senders (its creation) and receivers (its revocation).
 * - Each node says what it does with the events: its uses' stages (ex:
 *   "creates", "img.src =", "img's load listener revokes"; see `stageTags`).
 * - The legend's platforms dim what isn't on one, without moving anything,
 *   so that each platform's picture is the same picture: the same lines
 *   through the same stations, and only its boxes lit.
 */

const WUT_FAMILIES = ["windows", "mac", "linux", "android", "ios"];
const WUT_FAMILY_NAMES = {
  windows: "Windows", mac: "macOS", linux: "Linux", android: "Android", ios: "iOS",
};
// (The lines' colors are mozsearch.css's --wut-line-N, the dataviz palette's
// categorical slots, in order.)
const WUT_COLORS = 8;
const WUT_DASHES = [null, null, null, "7 3", "2 3", "9 3 2 3", "1 3", "12 4"];

// A node's use of an event's name (see `WutView::nodeJumps`): its own, if
// it's a call's (ex: `URL.createObjectURL(...)`'s "createObjectURL"), or the
// call's it's in (ex: "notifyObservers", around an observer topic's string),
// but a receiver's (whose use is a comparison, ex: `topic == "..."`, or
// `strcmp(aTopic, "...")`), which is the event's.
function wutUseName(use) {
  const [start, end] = use.bounds;
  const text = use.line.slice(start, end);
  if (/^[A-Za-z_$][\w$]*$/.test(text) && /^\s*\(/.test(use.line.slice(end))) {
    return text;
  }
  if (use.slot !== "recv") {
    // (The innermost call whose parenthesis is open before the use.)
    let depth = 0;
    const before = use.line.slice(0, start);
    for (let k = before.length - 1; k >= 0; k--) {
      if (before[k] === ")") {
        depth++;
      } else if (before[k] === "(") {
        if (depth === 0) {
          const name = before.slice(0, k).match(/([A-Za-z_$][\w$]*)\s*$/);
          if (name) {
            return name[1];
          }
          break;
        }
        depth--;
      }
    }
  }
  return use.event;
}

// The name a summary lists a node by: its class's, or its own, if it's
// not a method's (a free function's, or a JS module's top-level one); a
// lambda's creator's (see `lambdaCreator`); and js-analyze's "Class#method"'s
// class.
function wutSummaryName(sym, pretty) {
  const info = (typeof SYM_INFO !== "undefined" && SYM_INFO[sym]) || {};
  const lambda = pretty.match(/^(.*)::[^:]+::\(lambda\d*\)$/);
  if (lambda) {
    const creator = info.meta?.lambdaCreator;
    const creatorInfo = creator && typeof SYM_INFO !== "undefined" && SYM_INFO[creator];
    if (creatorInfo) {
      return wutSummaryName(creator, creatorInfo.pretty || "");
    }
    return pretty.replace(/::\(lambda\d*\)$/, "").split("::").slice(-2).join("::");
  }
  const parent = info.meta?.parentsym;
  if (parent?.startsWith("T_") && !/^T_[0-9a-f]{16}$/.test(parent)) {
    return parent.slice(2).split("::").pop();
  }
  if (pretty.includes("#") && !pretty.includes("::")) {
    return pretty.split("#")[0] || pretty.slice(1);
  }
  return pretty.split("::").pop();
}

// Platform families' names, as one: "Desktop" for Linux's, macOS' and
// Windows'.
function wutFamiliesLabel(families) {
  const desktop = ["linux", "mac", "windows"];
  if (families.length === 3 && desktop.every(family => families.includes(family))) {
    return "Desktop";
  }
  return families.map(family => WUT_FAMILY_NAMES[family] || family).join(" + ");
}

// The lane of files whose builds' platform families are `families` (see
// `AbstractServer::path_platforms`): its key, name and order.
function wutLane(families) {
  if (!families || !families.length) {
    return { key: "none", label: "No platform data", order: 90, families: null };
  }
  // (Or every family, ex: a symbol defined in each platform's copy of a
  // generated file, `__GENERATED__/__PLATFORM__/`.)
  if (families.includes("all") || WUT_FAMILIES.every(family => families.includes(family))) {
    return { key: "all", label: "All platforms", order: 80, families: null };
  }
  const known = WUT_FAMILIES.filter(family => families.includes(family));
  const others = families.filter(family => !WUT_FAMILIES.includes(family)).sort();
  const sorted = [...known, ...others];
  const first = WUT_FAMILIES.indexOf(sorted[0]);
  return {
    key: sorted.join(","),
    label: wutFamiliesLabel(sorted),
    order: (first < 0 ? 7 : first) * 10 + sorted.length,
    families: sorted,
  };
}

class WutView {
  constructor(wut, input) {
    this.wut = wut;
    this.eventIndex = new Map(wut.events.map((event, i) => [event.sym, i]));
    this.senders = new Set(wut.senders);
    this.receivers = new Set(wut.receivers);
    this.users = new Set(wut.users || []);
    this.split = wut.split === "owner";
    // (Split events' colors are their events', in order, ex: every blob URL
    // owner's line is the first color.)
    const parents = [...new Set(wut.events.map(event => event.parent || event.sym))];
    this.colorIndex = wut.events.map(event => parents.indexOf(event.parent || event.sym));
    this.computeCarries(input.edges || []);
    // (For the context menu's "Go to use of ..." items.)
    window.graphNodeJumps = syms => this.nodeJumps(syms);
  }

  /**
   * A node's uses of the events, as its context menu's "Go to use of ..."
   * items (see context-menu.js): each one's name, that of the call it's in
   * (ex: "createObjectURL", the use's own, or "notifyObservers", around an
   * observer topic's string), or the event's, for a receiver's comparison
   * (ex: `topic == "network:link-status-changed"`), and where it is.
   */
  nodeJumps(syms) {
    const jumps = [];
    for (const sym of syms) {
      for (const use of this.wut.uses?.[sym] || []) {
        const jump = {
          name: wutUseName(use),
          where: `(${use.path.split("/").pop()}:${use.lno})`,
          path: use.path,
          lno: use.lno,
        };
        // (A use of an event's value, by what it does, ex: "Go to use:
        // img.src ="; and a receive in an event listener, ex: "Go to use of
        // revokeObjectURL, img's load listener".)
        if (use.slot === "use" && use.how) {
          jump.verb = "Go to use:";
          jump.name = use.how;
        } else if (use.slot === "recv" && /listener/.test(use.how || "")) {
          jump.detail = use.how.replace(/ revokes$/, "");
        }
        jumps.push(jump);
      }
    }
    return jumps;
  }

  /**
   * A node's tags saying what it does with the events, by its uses' stages
   * (their slots, and what they do; see cmd_wut.rs's `RecordedUse`): ex:
   * "creates", for a blob URL's `URL.createObjectURL`; "img.src =", a use of
   * one; and "img's load listener revokes", revoking one once its image is
   * loaded.  (None for observer topics' senders and receivers, whose roles
   * are their boxes'.)
   */
  stageTags(block) {
    if (!this.isBlob()) {
      return [];
    }
    const tags = new Map();
    for (const use of block.syms.flatMap(sym => this.wut.uses?.[sym] || [])) {
      const where = `${use.path.split("/").pop()}:${use.lno}`;
      let text;
      let title;
      switch (use.slot) {
        case "send":
          [text, title] = ["creates", `Creates a blob URL (${where})`];
          break;
        case "use":
          [text, title] = [use.how || "uses", `Uses a blob URL: ${use.how || "?"} (${where})`];
          break;
        case "recv":
          [text, title] = [use.how || "revokes", `Revokes a blob URL${/listener/.test(use.how || "") ? ` in ${use.how.replace(/ revokes$/, "")}` : ""} (${where})`];
          break;
        default:
          [text, title] = ["creates and revokes", `Creates and revokes blob URLs (${where})`];
      }
      const key = `${use.slot}:${text}`;
      if (tags.has(key)) {
        tags.get(key).title += `\n${title}`;
      } else {
        tags.set(key, { stage: use.slot, text, title });
      }
    }
    const order = { send: 0, both: 1, use: 2, recv: 3 };
    return [...tags.values()].sort((a, b) => (order[a.stage] ?? 9) - (order[b.stage] ?? 9));
  }

  // Whether its events are blob URLs (whose senders create them, and whose
  // receivers revoke them).
  isBlob() {
    return this.wut.events.some(event => (event.parent || event.sym).startsWith("BLOBURL_"));
  }

  // Add a block's stage tags (see `stageTags`) to its node.
  decorateStages(block, node) {
    const tags = this.stageTags(block);
    if (!tags.length) {
      return;
    }
    const box = document.createElement("div");
    box.classList.add("wut-stages");
    for (const tag of tags.slice(0, 4)) {
      const span = document.createElement("span");
      span.classList.add("wut-stage", `wut-stage-${tag.stage}`);
      span.textContent = tag.text;
      span.title = tag.title;
      box.append(span);
    }
    if (tags.length > 4) {
      const more = document.createElement("span");
      more.classList.add("wut-stage");
      more.textContent = `+${tags.length - 4}`;
      more.title = tags.slice(4).map(tag => tag.title).join("\n");
      box.append(more);
    }
    node.append(box);
  }

  // A sender's lane by its subsystem (with `wut-lanes:subsystem`, ex: blob
  // URLs', which are mostly every platform's or desktop's JS), in the
  // subsystems' order; its platforms are its summary's, if they're some.
  subsystemLane(sym) {
    if (!this.subsystemOrder) {
      const subsystems = new Set(this.wut.senders.map(sender => this.subsystemOf(sender)));
      this.subsystemOrder = new Map([...subsystems].sort().map((name, i) => [name, i]));
    }
    const subsystem = this.subsystemOf(sym);
    return {
      key: `subsystem:${subsystem}`, label: subsystem, order: this.subsystemOrder.get(subsystem),
      families: null, subsystem: true,
    };
  }

  // (Or its file's, for a symbol with no structured record, ex: js-analyze's;
  // see cmd_wut.rs's `subsystems`.)
  subsystemOf(sym) {
    return (typeof SYM_INFO !== "undefined" && SYM_INFO[sym]?.meta?.subsystem) ||
      this.wut.subsystems?.[sym] || "Unknown subsystem";
  }

  color(i) {
    const c = this.colorIndex?.[i] ?? i;
    return { stroke: `var(--wut-line-${(c % WUT_COLORS) + 1})`, dash: WUT_DASHES[c] || null };
  }

  // An expanded box's blocks' uses' code: the traces of their values (see
  // cmd_wut.rs's `observer_follows` and `value_place`), as dataflow subway
  // maps' queries (forward from where a made (sent) value goes, or where a
  // received notification's payload goes; backward from where a revoked
  // (received) one, or a sent notification's payload, comes from), and then
  // the uses' lines, as their source pages, so that every box has its code,
  // whether or not dataflow follows its values (ex: an observer's which
  // doesn't use the notification's data, or JS without TypeScript's
  // analysis): a block without uses (ex: a sender's caller, as Linux's
  // NetlinkService's) by its definition.
  traces(blocks) {
    const tree = document.getElementById("data")?.getAttribute("data-tree") || "";
    const quote = value => `'${value.replace(/[\\']/g, c => `\\${c}`)}'`;
    const traces = [];
    const lines = [];
    const definitions = [];
    for (const block of blocks) {
      const uses = block.syms.flatMap(sym => this.wut.uses?.[sym] || []);
      const def = (typeof SYM_INFO !== "undefined" && SYM_INFO[block.syms[0]]?.jumps?.def) || null;
      const name = block.pretty.split("::").pop();
      if (!uses.length && def) {
        const [path, lno] = def.split("#");
        definitions.push({
          label: `${name}'s definition (${path.split("/").pop()}:${lno})`,
          href: `/${tree}/source/${def}`,
        });
      } else if (!uses.length) {
        // (Its definitions, if it has several, ex: each platform's
        // nsNetworkLinkService::Init.)
        definitions.push({
          label: `${name}'s definitions`,
          href: searchUrl(tree, `symbol:${encodeURIComponent(block.syms.join(","))}`),
        });
      }
      for (const use of uses) {
        const where = `${block.pretty.split("::").pop()} (${use.path.split("/").pop()}:${use.lno})`;
        for (const follow of use.follows || []) {
          const forward = follow.direction === "forward";
          const query = `follow-${follow.direction}:${quote(follow.sym)} ` +
            `follow-at:${quote(`${use.path}#${use.lno}`)} follow-hops:2`;
          // (A notification's payload by its name in the code, a blob URL by
          // what's done with it.)
          const what = follow.name
            ? `Where ${follow.name} ${forward ? "goes" : "comes from"}`
            : `${forward ? "Where" : "What"} ${wutUseName(use)}'s ` +
              `${forward ? "value goes" : "argument comes from"}`;
          traces.push({
            label: `${what}: ${where}`,
            href: `/${tree}/query/default?q=${encodeURIComponent(query)}`,
            trace: true,
          });
        }
        lines.push({
          label: `${wutUseName(use)}: ${where}`,
          href: `/${tree}/source/${use.path}#${use.lno}`,
        });
      }
    }
    return [...traces, ...lines, ...definitions];
  }

  /**
   * An expanded box's header's link to its code's traces (see `traces`): a
   * link (so it opens in a new tab or window, and can be copied), which
   * opens a lightbox over the diagram (see `openLightbox`) when it's
   * clicked.
   */
  traceLink(cluster) {
    if (cluster.collapsed || cluster.kind === "root") {
      return null;
    }
    const traces = this.traces(blocksWithin(cluster));
    if (!traces.length) {
      return null;
    }
    const link = document.createElement("a");
    link.classList.add("wut-trace-link");
    link.href = traces[0].href;
    link.textContent = "⤢ in its code";
    link.title = `Its code${traces[0].trace ? ", as the subway map of a trace" : ""}: ${traces[0].label}` +
      (traces.length > 1 ? ` (and ${traces.length - 1} more)` : "");
    // (Not the viewport's panning.)
    link.addEventListener("pointerdown", event => event.stopPropagation());
    link.addEventListener("click", event => {
      if (event.button !== 0 || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) {
        return;
      }
      event.preventDefault();
      event.stopPropagation();
      this.openLightbox(traces, 0);
    });
    return link;
  }

  /**
   * A lightbox over the diagram, of a trace's page (in a frame), with a
   * picker of the box's other traces, a link to open it on its own, and a
   * close button (as Escape and clicking outside it), which goes back to the
   * diagram as it was, without navigating.
   */
  openLightbox(traces, index) {
    document.querySelector(".wut-lightbox-backdrop")?.remove();
    const backdrop = document.createElement("div");
    backdrop.classList.add("wut-lightbox-backdrop");
    const box = document.createElement("div");
    box.classList.add("wut-lightbox");
    box.setAttribute("role", "dialog");
    box.setAttribute("aria-modal", "true");
    const bar = document.createElement("div");
    bar.classList.add("wut-lightbox-bar");
    const frame = document.createElement("iframe");
    frame.classList.add("wut-lightbox-frame");
    const open = document.createElement("a");
    open.target = "_blank";
    open.textContent = "Open on its own";
    const show = i => {
      frame.src = traces[i].href;
      open.href = traces[i].href;
      frame.title = traces[i].label;
    };
    if (traces.length > 1) {
      const picker = document.createElement("select");
      traces.forEach((trace, i) => {
        const option = document.createElement("option");
        option.value = String(i);
        option.textContent = trace.label;
        picker.append(option);
      });
      picker.value = String(index);
      picker.addEventListener("change", () => show(Number(picker.value)));
      bar.append(picker);
    } else {
      const label = document.createElement("span");
      label.textContent = traces[index].label;
      bar.append(label);
    }
    const close = document.createElement("button");
    close.type = "button";
    close.classList.add("wut-lightbox-close");
    close.textContent = "×";
    close.title = "Back to the diagram";
    const dismiss = () => {
      backdrop.remove();
      document.removeEventListener("keydown", onKey, true);
    };
    const onKey = event => {
      if (event.key === "Escape") {
        event.preventDefault();
        dismiss();
      }
    };
    close.addEventListener("click", dismiss);
    backdrop.addEventListener("click", event => {
      if (event.target === backdrop) {
        dismiss();
      }
    });
    document.addEventListener("keydown", onKey, true);
    bar.append(open, close);
    box.append(bar, frame);
    backdrop.append(box);
    document.body.append(backdrop);
    show(index);
    close.focus();
  }

  // A split event's diagram's box's name (see `WutSplit::Owner`): its owner
  // and how many of its functions make, use and revoke (send, use and
  // receive) it, in that order, its lifetime's.
  flowLabel(i) {
    const event = this.wut.events[i];
    const [made, used, unmade] = event.parent?.startsWith("BLOBURL_")
      ? ["create", "use", "revoke"] : ["send", "use", "receive"];
    // (Ex: "1 creates", "2 create", "nothing revokes"; and uses only if
    // there are some, as they're only those in the file making it.)
    const count = (n, verb) => (n === 0 ? `nothing ${verb}s` : `${n} ${verb}${n === 1 ? "s" : ""}`);
    const counts = [count(event.senders, made)];
    if (event.users) {
      counts.push(count(event.users, used));
    }
    // (And how many of its revocations are in event listeners, ex: "(1 on
    // load)", an image revoking its blob URL once it's loaded.)
    const on = Object.entries(event.revoked_on || {}).map(([name, n]) => `${n} on ${name}`);
    counts.push(count(event.receivers, unmade) + (on.length ? ` (${on.join(", ")})` : ""));
    return `${event.owner} — ${counts.join(", ")}`;
  }

  // The split event a node is of: its own, a station's, or the first its
  // calls lead to or come from.
  flowOf(block) {
    const sym = block.syms[0];
    if (this.eventIndex.has(sym)) {
      return this.eventIndex.get(sym);
    }
    const carried = [...this.blockCarries(block)];
    return carried.length ? Math.min(...carried) : null;
  }

  // Which events each symbol is on the way to (a sender's, by the calls
  // through senders to them) or from (a receiver's), as `this.carries`.
  computeCarries(edges) {
    const callers = new Map();
    const callees = new Map();
    for (const { from, to } of edges) {
      if (!callers.has(to)) {
        callers.set(to, []);
      }
      callers.get(to).push(from);
      if (!callees.has(from)) {
        callees.set(from, []);
      }
      callees.get(from).push(to);
    }
    this.carries = new Map();
    const mark = (sym, i) => {
      if (!this.carries.has(sym)) {
        this.carries.set(sym, new Set());
      }
      const set = this.carries.get(sym);
      const had = set.has(i);
      set.add(i);
      return !had;
    };
    // (Downstream of an event are its receivers and its users.)
    const downstream = new Set([...this.receivers, ...this.users]);
    for (const [sym, i] of this.eventIndex) {
      mark(sym, i);
      for (const [next, side] of [[callers, this.senders], [callees, downstream]]) {
        const queue = [sym];
        while (queue.length) {
          const current = queue.shift();
          for (const other of next.get(current) || []) {
            if (side.has(other) && mark(other, i)) {
              queue.push(other);
            }
          }
        }
      }
    }
  }

  // The events a block's symbols carry.
  blockCarries(block) {
    const events = new Set();
    for (const sym of block.syms) {
      for (const i of this.carries.get(sym) || []) {
        events.add(i);
      }
    }
    return events;
  }

  role(block) {
    const sym = block.syms[0];
    if (this.eventIndex.has(sym)) {
      return "event";
    }
    if (this.senders.has(sym)) {
      return "sender";
    }
    if (this.receivers.has(sym)) {
      return "receiver";
    }
    return this.users.has(sym) ? "user" : null;
  }

  // The platform families a block is on: null for every one's (its files are
  // all platforms', or have no platform data).
  blockFamilies(block) {
    return wutLane(this.wut.platforms[block.syms[0]]).families;
  }

  // The events an edge (a graph.js edge, between blocks) carries: a
  // sender's call carries those its callee is on the way to, a receiver's
  // call those its caller is on the way from.
  edgeCarries(edge) {
    const [from, to] = [fromOf(edge), toOf(edge)];
    const [fromRole, toRole] = [this.role(from), this.role(to)];
    if (toRole === "event" && fromRole !== "receiver") {
      return this.blockCarries(to);
    }
    if (fromRole === "event") {
      return this.blockCarries(from);
    }
    if (fromRole === "sender" && toRole === "sender") {
      return this.blockCarries(to);
    }
    const downstream = role => role === "receiver" || role === "user";
    if (downstream(fromRole) && downstream(toRole)) {
      return this.blockCarries(from);
    }
    return new Set();
  }

  // The platforms (families) something with blocks `blocks` is on, for the
  // legend's platform buttons: those of any of its blocks, every one for a
  // block on all of them.
  onFamilies(blocks) {
    const on = new Set();
    for (const block of blocks) {
      for (const family of this.blockFamilies(block) || WUT_FAMILIES) {
        on.add(family);
      }
    }
    return [...on];
  }

  // A UI element's node's decoration (see cmd_wut.rs's `ui_element`): its
  // tag and the element it's in, over its id, and its label, under it.
  decorateUI(block, node) {
    const ui = this.wut.ui?.[block.syms[0]];
    if (!ui) {
      return;
    }
    node.classList.add("wut-ui");
    const tag = document.createElement("div");
    tag.classList.add("interactive-graph-block-tag", "wut-ui-tag");
    tag.textContent = ui.container ? `${ui.tag} in #${ui.container}` : ui.tag;
    node.prepend(tag);
    if (ui.label) {
      const label = document.createElement("div");
      label.classList.add("wut-ui-label");
      label.textContent = `“${ui.label}”`;
      node.append(label);
    }
    // (Its screenshot's crop, when it's hovered, and "Show #id in a
    // screenshot" in its menu; see ui-screenshots.js.)
    const id = block.syms[0].slice("UI_".length);
    window.UIScreenshots?.forId(id).then(found => {
      if (!found) {
        return;
      }
      node.classList.add("wut-ui-shot");
      node.addEventListener("mouseenter", () => UIScreenshots.hoverSoon(node, id, found.data));
      node.addEventListener("mouseleave", () => UIScreenshots.unhoverSoon());
      node.addEventListener("click", () => UIScreenshots.dismissHover());
    });
  }

  clusterPath(block, currentTree) {
    const role = this.role(block);
    const sym = block.syms[0];
    // (UI elements, whose handlers lead to the senders, in a box of their
    // own, first; see ui_markup.toml.)
    if (sym.startsWith("UI_")) {
      block.decorate = node => {
        node.dataset.wutOn = this.onFamilies([block]).join(" ");
        this.decorateUI(block, node);
      };
      const full = "UI elements whose commands or clicks lead here";
      if (this.split) {
        const i = this.flowOf(block);
        if (i === null) {
          return [];
        }
        return [
          { key: `flow:${i}`, label: this.flowLabel(i), kind: "flow", keep: true,
            full: `${this.wut.events[i].pretty} in ${this.wut.events[i].path}`, view: { flow: i } },
          { key: `ui@${i}`, label: "UI", kind: "area", keep: true, full },
        ];
      }
      return [{ key: "lane:ui", label: "UI", kind: "lane", keep: true, full,
                view: { key: "ui", label: "UI", order: -1, families: null, ui: true } }];
    }
    // (A lambda's class is its function's, by its pretty name, rather than
    // its closure type's, ex: "nsNetworkLinkService::OnLinkUp::(lambda1)"'s.)
    let classStep = graphClusterPath(sym, currentTree, false).filter(step => step.kind === "class");
    const lambda = block.pretty.match(/^(.*)::[^:]+::\(lambda\d*\)$/);
    if (lambda) {
      classStep = [{ key: `class:${currentTree}:T_${lambda[1]}`, label: lambda[1].split("::").pop(),
                     kind: "class", full: lambda[1] }];
    }
    // (Split by owners, each split event's nodes are a diagram of their own.)
    if (this.split) {
      const i = this.flowOf(block);
      const flow = i === null ? [] : [{
        key: `flow:${i}`, label: this.flowLabel(i), kind: "flow", keep: true,
        full: `${this.wut.events[i].pretty} in ${this.wut.events[i].path}`, view: { flow: i },
      }];
      if (role === "event") {
        block.decorate = node => {
          node.classList.add("wut-event");
          node.style.setProperty("--wut-color", this.color(i).stroke);
        };
        return flow;
      }
      block.decorate = node => {
        node.dataset.wutOn = this.onFamilies([block]).join(" ");
        this.decorateStages(block, node);
      };
      return [...flow, ...classStep.map(step => ({ ...step, key: `${step.key}@${i}` }))];
    }
    if (role === "event") {
      const i = this.eventIndex.get(sym);
      block.decorate = node => {
        node.classList.add("wut-event");
        node.style.setProperty("--wut-color", this.color(i).stroke);
      };
      return [];
    }
    const families = this.blockFamilies(block);
    if (role === "sender") {
      const lane = this.wut.lanes === "subsystem"
        ? this.subsystemLane(sym)
        : wutLane(this.wut.platforms[sym]);
      block.decorate = node => {
        node.dataset.wutOn = this.onFamilies([block]).join(" ");
        this.decorateStages(block, node);
      };
      // (A class's cluster is its lane's, as two platforms' implementations
      // of a class are of one class symbol, ex: nsNetworkLinkService's.)
      return [
        { key: `lane:${lane.key}`, label: lane.label, kind: "lane", keep: true,
          full: lane.subsystem ? `Senders in ${lane.label}`
            : `Senders whose files ${lane.families ? `are only ${lane.label}'s` : lane.key === "all" ? "every platform builds" : "have no platform data"}`,
          view: lane },
        ...classStep.map(step => ({ ...step, key: `${step.key}@${lane.key}` })),
      ];
    }
    block.decorate = node => {
      node.dataset.wutOn = this.onFamilies([block]).join(" ");
      if (families) {
        const tag = document.createElement("div");
        tag.classList.add("interactive-graph-block-tag", "wut-platform-tag");
        tag.textContent = wutFamiliesLabel(families);
        node.prepend(tag);
      }
      this.decorateStages(block, node);
    };
    // (A receiver's subsystem's box, under the events, whose lines go to
    // it, by the subsystem's whole name; and a user's, apart from them.)
    const subsystem = this.subsystemOf(sym);
    if (role === "user") {
      return [
        { key: `users:${subsystem}`, label: `Uses in ${subsystem}`, kind: "area",
          full: `Where their values are used, in ${subsystem}`, keep: true, view: { receiver: true } },
        ...classStep,
      ];
    }
    // (A blob URL's receivers revoke it, apart from its users.)
    const label = this.isBlob() ? `Revokes in ${subsystem}` : subsystem;
    return [
      // (Not a "subsystem" cluster, which graph-clusters.js splits when its
      // blocks don't call one another, as receivers mostly don't.)
      { key: `receivers:${subsystem}`, label, kind: "area",
        full: `Receivers in ${subsystem}`, keep: true, view: { receiver: true } },
      ...classStep,
    ];
  }

  options() {
    const currentTree = document.getElementById("data")?.getAttribute("data-tree") || "";
    return {
      clusterBy: () => block => this.clusterPath(block, currentTree),
      // (Split, each owner's diagram at its size, rows of them as wide as
      // the viewport, down the page, rather than all of them fit to it.)
      naturalSize: this.split,
      hubPortals: false,
      // (Each receiver's own lines, not one to a group of them.)
      fans: false,
      // (The platforms' senders' boxes side by side, in the first row.)
      clusterRoots: item => !isBlock(item) && item.kind === "lane",
      rank: item => {
        if (isBlock(item)) {
          return this.role(item) === "event" ? 1000 + this.eventIndex.get(item.syms[0]) : null;
        }
        if (item.kind === "lane") {
          return item.view.order;
        }
        return null;
      },
      collapsedByDefault: cluster =>
        !this.split && (cluster.kind === "lane" || (!!cluster.view?.receiver && cluster.parent?.kind === "root")),
      clusterSummary: (cluster, blocks) => this.summary(cluster, blocks),
      edgeColors: originals => {
        const events = new Set();
        for (const edge of originals) {
          for (const i of this.edgeCarries(edge)) {
            events.add(i);
          }
        }
        return [...events].sort((a, b) => a - b).map(i => this.color(i));
      },
      // (A stub's tooltip names the events its edge carries, as its colors
      // show them.)
      edgeLabel: edge => [...this.edgeCarries(edge)].sort((a, b) => a - b)
        .map(i => this.wut.events[i].pretty).join(", "),
      edgeGroup: (g, originals) => {
        const on = new Set();
        for (const edge of originals) {
          const a = this.onFamilies([fromOf(edge)]);
          const b = new Set(this.onFamilies([toOf(edge)]));
          for (const family of a.filter(family => b.has(family))) {
            on.add(family);
          }
        }
        g.dataset.wutOn = [...on].join(" ");
      },
      afterLayout: graph => this.afterLayout(graph),
      clusterHeaderExtra: cluster => this.traceLink(cluster),
    };
  }

  // A collapsed cluster's summary: its classes (and their directories), how
  // many functions, and the events it sends or receives.
  summary(cluster, blocks) {
    const box = document.createElement("div");
    box.classList.add("interactive-graph-cluster-summary", "wut-summary");
    const classes = new Map();
    for (const block of blocks) {
      const info = (typeof SYM_INFO !== "undefined" && SYM_INFO[block.syms[0]]) || {};
      const name = wutSummaryName(block.syms[0], block.pretty);
      const def = info.jumps?.def?.split("#")[0];
      const dir = def ? def.split("/").slice(0, -1).join("/") : "";
      if (!classes.has(name)) {
        classes.set(name, new Set());
      }
      if (dir) {
        classes.get(name).add(dir);
      }
    }
    const list = document.createElement("ul");
    // (And their platforms, if they're platform-specific, ex: a receiver's.)
    const families = new Map();
    for (const block of blocks) {
      const name = wutSummaryName(block.syms[0], block.pretty);
      if (!families.has(name)) {
        families.set(name, new Set());
      }
      for (const family of this.blockFamilies(block) || ["*"]) {
        families.get(name).add(family);
      }
    }
    for (const [name, dirs] of [...classes].slice(0, 5)) {
      const item = document.createElement("li");
      const code = document.createElement("code");
      code.textContent = name;
      item.append(code);
      const on = [...families.get(name)];
      if (!cluster.view?.families && !on.includes("*")) {
        const tag = document.createElement("span");
        tag.classList.add("wut-platform-tag");
        tag.textContent = ` ${wutFamiliesLabel(WUT_FAMILIES.filter(family => on.includes(family)))}`;
        item.append(tag);
      }
      if (dirs.size) {
        const where = document.createElement("span");
        where.classList.add("wut-dir");
        where.textContent = ` ${[...dirs].slice(0, 2).join(", ")}`;
        item.append(where);
      }
      list.append(item);
    }
    if (classes.size > 5) {
      const item = document.createElement("li");
      item.textContent = `and ${classes.size - 5} more`;
      list.append(item);
    }
    const count = document.createElement("div");
    count.classList.add("wut-count");
    count.textContent = `${blocks.length} function${blocks.length == 1 ? "" : "s"}`;
    const events = new Set();
    for (const block of blocks) {
      for (const i of this.blockCarries(block)) {
        events.add(i);
      }
    }
    const dots = document.createElement("div");
    dots.classList.add("wut-dots");
    for (const i of [...events].sort((a, b) => a - b)) {
      const dot = document.createElement("span");
      dot.classList.add("wut-dot");
      dot.style.setProperty("--wut-color", this.color(i).stroke);
      dot.title = this.wut.events[i].pretty;
      dots.append(dot);
    }
    box.append(list, count, dots);
    return box;
  }

  afterLayout(graph) {
    // (Its clusters' platforms, for the legend's buttons.)
    const visit = cluster => {
      if (cluster.boxNode) {
        cluster.boxNode.dataset.wutOn = this.onFamilies(blocksWithin(cluster)).join(" ");
        // (A split event's diagram with no receivers, ex: an owner's blob
        // URLs it doesn't revoke.)
        if (cluster.view?.flow !== undefined && !this.wut.events[cluster.view.flow].receivers) {
          cluster.boxNode.classList.add("wut-flow-unpaired");
        }
      }
      if (!cluster.collapsed) {
        cluster.children.forEach(visit);
      }
    };
    visit(graph.clusterRoot);
    this.addLegend(graph);
    this.applyPlatform(graph);
  }

  addLegend(graph) {
    // (A bar over the viewport, not over the diagram.)
    const viewport = document.getElementById("interactive-graph-viewport");
    const base = viewport?.parentElement;
    if (!base || base.querySelector(".wut-legend")) {
      return;
    }
    const legend = document.createElement("div");
    legend.classList.add("wut-legend");
    // (Not the viewport's panning.)
    legend.addEventListener("pointerdown", event => event.stopPropagation());
    const title = document.createElement("div");
    title.classList.add("wut-legend-title");
    title.textContent = this.isBlob()
      ? "What creates blob URLs, where they're used, and what revokes them:"
      : "What sends these events, on which platforms, and what receives them:";
    legend.append(title);
    const events = document.createElement("ul");
    // (Split, each event once, with its owners' count, and how many make it
    // but don't revoke it, or send it but don't receive it.)
    const shown = this.split
      ? this.wut.events.map((event, i) => [event, i])
        .filter(([event], i, all) => all.findIndex(([other]) => other.parent === event.parent) === i)
      : this.wut.events.map((event, i) => [event, i]);
    shown.forEach(([event, i]) => {
      const item = document.createElement("li");
      const svg = document.createElementNS(SVG_NS, "svg");
      svg.setAttribute("width", "28");
      svg.setAttribute("height", "8");
      svg.classList.add("wut-swatch");
      const line = document.createElementNS(SVG_NS, "line");
      line.setAttribute("x1", "1");
      line.setAttribute("x2", "27");
      line.setAttribute("y1", "4");
      line.setAttribute("y2", "4");
      const color = this.color(i);
      line.style.stroke = color.stroke;
      if (color.dash) {
        line.style.strokeDasharray = color.dash;
      }
      svg.append(line);
      const name = document.createElement("code");
      name.textContent = event.pretty;
      const files = document.createElement("span");
      files.classList.add("wut-dir");
      if (this.split) {
        const owners = this.wut.events.filter(other => other.parent === event.parent);
        const unpaired = owners.filter(other => !other.receivers).length;
        const [made, unmade] = event.parent.startsWith("BLOBURL_")
          ? ["make them", "revoke them"] : ["send it", "receive it"];
        files.textContent = ` in ${owners.length} owners' diagrams (classes or files); ` +
          `${unpaired} ${made} but don't ${unmade} (dashed)`;
        files.title = owners.map(other => `${other.owner}: ${other.path}`).join("\n");
      } else {
        files.textContent = ` ${this.isBlob() ? "created in" : "sent from"} ${event.files.length} file${event.files.length == 1 ? "" : "s"}`;
        files.title = event.files.join("\n");
      }
      item.append(svg, name, files);
      events.append(item);
    });
    legend.append(events);
    const platforms = document.createElement("div");
    platforms.classList.add("wut-platforms");
    platforms.append("Platform: ");
    for (const family of [null, ...WUT_FAMILIES]) {
      const button = document.createElement("button");
      button.type = "button";
      button.dataset.family = family || "";
      button.textContent = family ? WUT_FAMILY_NAMES[family] : "All";
      button.setAttribute("aria-pressed", String(family === (this.platform || null)));
      button.addEventListener("click", () => {
        this.platform = family;
        for (const other of platforms.querySelectorAll("button")) {
          other.setAttribute("aria-pressed", String(other === button));
        }
        this.applyPlatform(graph);
      });
      platforms.append(button);
    }
    legend.append(platforms);
    const hint = document.createElement("div");
    hint.classList.add("wut-hint");
    hint.textContent = "▸ on a box shows what's in it.";
    legend.append(hint);
    base.insertBefore(legend, viewport);
  }

  // Dim what isn't on the legend's platform, if it has one (see the
  // module's comment).
  applyPlatform(graph) {
    const family = this.platform;
    for (const node of graph.graphContainer.querySelectorAll("[data-wut-on]")) {
      node.classList.toggle("wut-dim", !!family && !node.dataset.wutOn.split(" ").includes(family));
    }
  }
}

/**
 * The query diagram's options for its graph's `wut` (see graph.js's load
 * handler).
 */
function wutOptions(wut, input) {
  return new WutView(wut, input).options();
}
window.wutOptions = wutOptions;
