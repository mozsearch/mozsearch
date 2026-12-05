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
 *   platforms noted if they're platform-specific.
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
    this.computeCarries(input.edges || []);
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
    return { stroke: `var(--wut-line-${(i % WUT_COLORS) + 1})`, dash: WUT_DASHES[i] || null };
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
    for (const [sym, i] of this.eventIndex) {
      mark(sym, i);
      for (const [next, side] of [[callers, this.senders], [callees, this.receivers]]) {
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
    return this.receivers.has(sym) ? "receiver" : null;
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
    if (fromRole === "receiver" && toRole === "receiver") {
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

  clusterPath(block, currentTree) {
    const role = this.role(block);
    const sym = block.syms[0];
    // (A lambda's class is its function's, by its pretty name, rather than
    // its closure type's, ex: "nsNetworkLinkService::OnLinkUp::(lambda1)"'s.)
    let classStep = graphClusterPath(sym, currentTree, false).filter(step => step.kind === "class");
    const lambda = block.pretty.match(/^(.*)::[^:]+::\(lambda\d*\)$/);
    if (lambda) {
      classStep = [{ key: `class:${currentTree}:T_${lambda[1]}`, label: lambda[1].split("::").pop(),
                     kind: "class", full: lambda[1] }];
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
      block.decorate = node => { node.dataset.wutOn = this.onFamilies([block]).join(" "); };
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
    };
    // (A receiver's subsystem's box, under the events, whose lines go to
    // it, by the subsystem's whole name.)
    const subsystem = this.subsystemOf(sym);
    return [
      // (Not a "subsystem" cluster, which graph-clusters.js splits when its
      // blocks don't call one another, as receivers mostly don't.)
      { key: `receivers:${subsystem}`, label: subsystem, kind: "area",
        full: `Receivers in ${subsystem}`, keep: true, view: { receiver: true } },
      ...classStep,
    ];
  }

  options() {
    const currentTree = document.getElementById("data")?.getAttribute("data-tree") || "";
    return {
      clusterBy: () => block => this.clusterPath(block, currentTree),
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
        cluster.kind === "lane" || (!!cluster.view?.receiver && cluster.parent?.kind === "root"),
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
    title.textContent = "What sends these events, on which platforms, and what receives them:";
    legend.append(title);
    const events = document.createElement("ul");
    this.wut.events.forEach((event, i) => {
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
      files.textContent = ` sent from ${event.files.length} file${event.files.length == 1 ? "" : "s"}`;
      files.title = event.files.join("\n");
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
