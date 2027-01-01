(() => {
  "use strict";

  const state = {
    diff: null,
    deps: null,
    summary: null,
    agent: null,
    activeView: "raw",
    diffMode: "unified", // "unified" | "split"
    statusFilter: "all",
    searchQuery: "",
    dirFilter: null,
    collapsedFiles: new Set(),
    collapsedDirs: new Set(),
    sidebarVisible: true,
    depFilter: "all",
    collapsedDepSections: new Set(),
    agentSeverityFilter: "all",
    summaryPollTimer: null,
    agentPollTimer: null,
    chatMessages: [],
    askBusy: false,
  };

  const els = {};

  function $(id) {
    return document.getElementById(id);
  }

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function svgEl(tag, attrs) {
    const node = document.createElementNS("http://www.w3.org/2000/svg", tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        node.setAttribute(k, String(v));
      }
    }
    return node;
  }

  function clearNode(node) {
    while (node.firstChild) {
      node.removeChild(node.firstChild);
    }
  }

  async function apiFetch(url, options) {
    const opts = options ? { ...options } : {};
    const method = String(opts.method || "GET").toUpperCase();
    if (method !== "GET" && method !== "HEAD") {
      const headers = new Headers(opts.headers || {});
      headers.set("X-Vdiff-Request", "1");
      opts.headers = headers;
    }
    const resp = await fetch(url, opts);
    const text = await resp.text();
    let data = null;
    try {
      data = text ? JSON.parse(text) : null;
    } catch (_) {
      data = { error: text || `HTTP ${resp.status}` };
    }
    return { ok: resp.ok, status: resp.status, data };
  }

  function initTheme() {
    let saved = null;
    try {
      saved = localStorage.getItem("vdiff-theme");
    } catch (_) {
      saved = null;
    }
    const theme = saved === "light" ? "light" : "dark";
    applyTheme(theme);
  }

  function applyTheme(theme) {
    document.documentElement.setAttribute("data-theme", theme);
    try {
      localStorage.setItem("vdiff-theme", theme);
    } catch (_) {
      // Ignore storage failures (e.g., restricted/private browsing contexts)
    }
    if (els.themeToggle) {
      els.themeToggle.textContent = theme === "dark" ? "Light" : "Dark";
    }
  }

  function cacheElements() {
    els.repoName = $("repo-name");
    els.targetKindBadge = $("target-kind-badge");
    els.rangeBadge = $("range-badge");
    els.commitSubject = $("commit-subject");
    els.statFiles = $("stat-files");
    els.statAdditions = $("stat-additions");
    els.statDeletions = $("stat-deletions");
    els.themeToggle = $("theme-toggle");

    els.tabRawCount = $("tab-raw-count");
    els.tabDepsCount = $("tab-deps-count");
    els.tabSummaryBadge = $("tab-summary-badge");
    els.tabAgentBadge = $("tab-agent-badge");

    els.treeSidebar = $("tree-sidebar");
    els.directoryTree = $("directory-tree");
    els.sidebarFilter = $("sidebar-filter");
    els.sidebarCollapseDirs = $("sidebar-collapse-dirs");
    els.dirFilterBanner = $("dir-filter-banner");
    els.dirFilterLabel = $("dir-filter-label");
    els.clearDirFilter = $("clear-dir-filter");

    els.toggleSidebarBtn = $("toggle-sidebar-btn");
    els.statusFilters = $("status-filters");
    els.visibleFilesCount = $("visible-files-count");
    els.expandAllBtn = $("expand-all-btn");
    els.collapseAllBtn = $("collapse-all-btn");
    els.modeUnifiedBtn = $("mode-unified-btn");
    els.modeSplitBtn = $("mode-split-btn");
    els.commitsDrawer = $("commits-drawer");
    els.diffFilesContainer = $("diff-files-container");

    els.depsFilters = $("deps-filters");
    els.depsKpiRow = $("deps-kpi-row");
    els.depsSectionsContainer = $("deps-sections-container");

    els.summaryModelPill = $("summary-model-pill");
    els.summaryExpandAll = $("summary-expand-all");
    els.summaryCollapseAll = $("summary-collapse-all");
    els.generateSummaryBtn = $("generate-summary-btn");
    els.summaryContent = $("summary-content");

    els.agentKindPill = $("agent-kind-pill");
    els.agentStatusPill = $("agent-status-pill");
    els.runAgentBtn = $("run-agent-btn");
    els.agentSeverityFilters = $("agent-severity-filters");
    els.agentContent = $("agent-content");

    els.askFocusFile = $("ask-focus-file");
    els.askClearBtn = $("ask-clear-btn");
    els.askNotice = $("ask-notice");
    els.askSuggestions = $("ask-suggestions");
    els.askMessages = $("ask-messages");
    els.askForm = $("ask-form");
    els.askInput = $("ask-input");
    els.askModelHint = $("ask-model-hint");
    els.askSubmitBtn = $("ask-submit-btn");
  }

  function bindEvents() {
    els.themeToggle.addEventListener("click", () => {
      const cur = document.documentElement.getAttribute("data-theme") || "dark";
      applyTheme(cur === "dark" ? "light" : "dark");
    });

    // Main tab navigation
    document.querySelectorAll(".nav-tab").forEach((btn) => {
      btn.addEventListener("click", () => {
        switchView(btn.dataset.view);
      });
    });

    // Sidebar filter & controls
    els.sidebarFilter.addEventListener("input", (e) => {
      state.searchQuery = e.target.value.trim().toLowerCase();
      renderDirectoryTree();
      renderRawDiff();
    });

    els.clearDirFilter.addEventListener("click", () => {
      state.dirFilter = null;
      renderDirectoryTree();
      renderRawDiff();
    });

    els.sidebarCollapseDirs.addEventListener("click", () => {
      if (!state.diff) return;
      const allDirs = collectDirPaths(state.diff.tree);
      if (state.collapsedDirs.size < allDirs.length) {
        allDirs.forEach((d) => state.collapsedDirs.add(d));
        els.sidebarCollapseDirs.textContent = "Unfold Dirs";
      } else {
        state.collapsedDirs.clear();
        els.sidebarCollapseDirs.textContent = "Fold Dirs";
      }
      renderDirectoryTree();
    });

    els.toggleSidebarBtn.addEventListener("click", () => {
      state.sidebarVisible = !state.sidebarVisible;
      els.treeSidebar.classList.toggle("hidden", !state.sidebarVisible);
      els.toggleSidebarBtn.textContent = state.sidebarVisible ? "Hide Tree" : "Show Tree";
    });

    els.statusFilters.addEventListener("click", (e) => {
      const btn = e.target.closest("[data-status]");
      if (!btn) return;
      state.statusFilter = btn.dataset.status;
      els.statusFilters.querySelectorAll(".filter-chip").forEach((c) => {
        c.classList.toggle("active", c === btn);
      });
      renderRawDiff();
    });

    els.expandAllBtn.addEventListener("click", () => {
      state.collapsedFiles.clear();
      renderRawDiff();
    });

    els.collapseAllBtn.addEventListener("click", () => {
      if (!state.diff) return;
      state.diff.files.forEach((f) => state.collapsedFiles.add(f.id));
      renderRawDiff();
    });

    els.modeUnifiedBtn.addEventListener("click", () => {
      state.diffMode = "unified";
      els.modeUnifiedBtn.classList.add("active");
      els.modeSplitBtn.classList.remove("active");
      renderRawDiff();
    });

    els.modeSplitBtn.addEventListener("click", () => {
      state.diffMode = "split";
      els.modeSplitBtn.classList.add("active");
      els.modeUnifiedBtn.classList.remove("active");
      renderRawDiff();
    });

    // Dependencies filter
    els.depsFilters.addEventListener("click", (e) => {
      const btn = e.target.closest("[data-dep-filter]");
      if (!btn) return;
      state.depFilter = btn.dataset.depFilter;
      els.depsFilters.querySelectorAll(".filter-chip").forEach((c) => {
        c.classList.toggle("active", c === btn);
      });
      renderDependencies();
    });

    // Summary controls
    els.generateSummaryBtn.addEventListener("click", () => {
      const force = Boolean(state.summary && state.summary.summary);
      generateSummary(force);
    });

    els.summaryExpandAll.addEventListener("click", () => {
      els.summaryContent
        .querySelectorAll(".summary-tree-group, .summary-subitem")
        .forEach((n) => n.classList.remove("collapsed"));
      els.summaryContent
        .querySelectorAll(".collapse-chevron")
        .forEach((c) => {
          c.textContent = "▾";
        });
    });

    els.summaryCollapseAll.addEventListener("click", () => {
      els.summaryContent
        .querySelectorAll(".summary-tree-group, .summary-subitem")
        .forEach((n) => n.classList.add("collapsed"));
      els.summaryContent
        .querySelectorAll(".collapse-chevron")
        .forEach((c) => {
          c.textContent = "▸";
        });
    });

    // Agent controls
    els.runAgentBtn.addEventListener("click", () => {
      triggerAgentRun();
    });

    els.agentSeverityFilters.addEventListener("click", (e) => {
      const btn = e.target.closest("[data-sev]");
      if (!btn) return;
      state.agentSeverityFilter = btn.dataset.sev;
      els.agentSeverityFilters.querySelectorAll(".filter-chip").forEach((c) => {
        c.classList.toggle("active", c === btn);
      });
      renderAgentInsights();
    });

    // Ask a Question controls
    els.askClearBtn.addEventListener("click", () => {
      state.chatMessages = [];
      renderAskMessages();
    });

    els.askSuggestions.addEventListener("click", (e) => {
      const chip = e.target.closest(".suggestion-chip");
      if (!chip || state.askBusy) return;
      els.askInput.value = chip.textContent;
      submitQuestion();
    });

    els.askForm.addEventListener("submit", (e) => {
      e.preventDefault();
      submitQuestion();
    });

    els.askInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        submitQuestion();
      }
    });
  }

  function switchView(viewName) {
    state.activeView = viewName;
    document.querySelectorAll(".nav-tab").forEach((btn) => {
      const active = btn.dataset.view === viewName;
      btn.classList.toggle("active", active);
      btn.setAttribute("aria-selected", active ? "true" : "false");
    });
    document.querySelectorAll(".view-panel").forEach((panel) => {
      panel.classList.toggle("active", panel.id === `view-${viewName}`);
    });
  }

  // Navigate to a specific file (and optional line number) in Raw Diff view
  function jumpToFile(filePath, lineNumber) {
    if (!state.diff) return;
    const targetFile = state.diff.files.find((f) => f.path === filePath);
    if (!targetFile) return;

    // Clear filters if they would hide the target file
    let needRerender = false;
    if (state.dirFilter && !filePath.startsWith(`${state.dirFilter}/`)) {
      state.dirFilter = null;
      needRerender = true;
    }
    if (state.searchQuery && !filePath.toLowerCase().includes(state.searchQuery)) {
      state.searchQuery = "";
      els.sidebarFilter.value = "";
      needRerender = true;
    }
    if (state.statusFilter !== "all" && targetFile.status !== state.statusFilter) {
      state.statusFilter = "all";
      els.statusFilters.querySelectorAll(".filter-chip").forEach((c) => {
        c.classList.toggle("active", c.dataset.status === "all");
      });
      needRerender = true;
    }
    if (state.collapsedFiles.has(targetFile.id)) {
      state.collapsedFiles.delete(targetFile.id);
      needRerender = true;
    }

    switchView("raw");
    if (needRerender) {
      renderDirectoryTree();
      renderRawDiff();
    }

    requestAnimationFrame(() => {
      const card = document.getElementById(targetFile.id);
      if (!card) return;

      // Clear previous line highlights
      document.querySelectorAll(".line-target-highlight").forEach((r) => {
        r.classList.remove("line-target-highlight");
      });

      let scrollEl = card;
      const parsedLine = Number(lineNumber);
      if (Number.isInteger(parsedLine) && parsedLine > 0) {
        const lineRow =
          card.querySelector(`[data-new-line="${parsedLine}"]`) ||
          card.querySelector(`[data-old-line="${parsedLine}"]`);
        if (lineRow) {
          lineRow.classList.add("line-target-highlight");
          scrollEl = lineRow;
        }
      }

      scrollEl.scrollIntoView({ behavior: "smooth", block: "center" });
      card.classList.add("flash-highlight");
      setTimeout(() => card.classList.remove("flash-highlight"), 1800);
    });
  }

  function createFileLinkChip(path, line, label) {
    const btn = el("button", "file-link-chip mono");
    btn.type = "button";
    const display = line ? `${path}:${line}` : path;
    btn.textContent = label ? `${display} — ${label}` : display;
    btn.title = `Jump to ${display} in Raw Diff`;
    btn.addEventListener("click", (e) => {
      e.stopPropagation();
      jumpToFile(path, line || null);
    });
    return btn;
  }

  // === Initial Data Load ===
  async function loadAll() {
    let diffRes;
    let depsRes;
    let summaryRes;
    let agentRes;
    try {
      [diffRes, depsRes, summaryRes, agentRes] = await Promise.all([
        apiFetch("/api/diff"),
        apiFetch("/api/dependencies"),
        apiFetch("/api/summary"),
        apiFetch("/api/agent-insights"),
      ]);
    } catch (err) {
      els.commitSubject.textContent = `Failed to reach vdiff server: ${err?.message || "network error"}`;
      return;
    }

    if (diffRes.ok && diffRes.data) {
      state.diff = diffRes.data;
      renderHeader();
      populateAskFiles();
      renderDirectoryTree();
      renderRawDiff();
    } else {
      els.commitSubject.textContent = "Failed to load diff data.";
    }

    if (depsRes.ok && depsRes.data) {
      state.deps = depsRes.data;
      els.tabDepsCount.textContent = String(state.deps.total_sections);
      renderDependencies();
    }

    if (summaryRes.ok && summaryRes.data) {
      state.summary = summaryRes.data;
      renderSummary();
      ensureSummaryPolling();
    }

    if (agentRes.ok && agentRes.data) {
      state.agent = agentRes.data;
      renderAgentInsights();
      ensureAgentPolling();
    }

    renderAskChrome();
  }

  function renderCommitEndpoint(shortSha, fullSha, refs, tags, roleLabel) {
    const group = el("span", "range-endpoint");
    const shaEl = el("code", "range-badge", shortSha);
    shaEl.title = `${roleLabel}: ${fullSha}`;
    group.appendChild(shaEl);

    const displayRefs = Array.isArray(refs) && refs.length > 0
      ? refs
      : (Array.isArray(tags) ? tags : []);

    if (displayRefs.length > 0) {
      const refsWrap = el("span", "range-refs");
      refsWrap.title = `${roleLabel} refs: ${displayRefs.join(", ")}`;
      refsWrap.appendChild(el("span", "range-refs-paren", "("));
      displayRefs.forEach((refName, idx) => {
        if (idx > 0) {
          refsWrap.appendChild(el("span", "range-refs-sep", ", "));
        }
        const refEl = el("span", "range-ref-name", refName);
        refsWrap.appendChild(refEl);
      });
      refsWrap.appendChild(el("span", "range-refs-paren", ")"));
      group.appendChild(refsWrap);
    }
    return group;
  }

  function renderHeader() {
    const { metadata, stats } = state.diff;
    document.title = `vdiff — ${metadata.repo_name} (${metadata.head_short_sha})`;
    els.repoName.textContent = metadata.repo_name;
    els.targetKindBadge.textContent = metadata.target_kind.replace("_", " ");
    clearNode(els.rangeBadge);
    els.rangeBadge.appendChild(
      renderCommitEndpoint(
        metadata.base_short_sha,
        metadata.base_sha,
        metadata.base_refs,
        metadata.base_tags,
        metadata.is_root_commit ? "Empty tree (root commit)" : "Source commit"
      )
    );
    els.rangeBadge.appendChild(el("span", "range-sep", ".."));
    els.rangeBadge.appendChild(
      renderCommitEndpoint(
        metadata.head_short_sha,
        metadata.head_sha,
        metadata.head_refs,
        metadata.head_tags,
        metadata.target_kind === "working_tree" ? "Working tree" : "Target commit"
      )
    );
    els.commitSubject.textContent = metadata.head_commit.author_name
      ? `${metadata.head_commit.subject} — ${metadata.head_commit.author_name}`
      : metadata.head_commit.subject;
    els.statFiles.textContent = `${stats.files_changed} file${stats.files_changed === 1 ? "" : "s"}`;
    els.statAdditions.textContent = `+${stats.additions}`;
    els.statDeletions.textContent = `-${stats.deletions}`;
    els.tabRawCount.textContent = String(stats.files_changed);

    // Multi-commit drawer if range has >1 commits
    clearNode(els.commitsDrawer);
    if (metadata.commits && metadata.commits.length > 1) {
      els.commitsDrawer.classList.remove("hidden");
      const details = el("details");
      const summary = el("summary", null, `${metadata.commits.length} commits in ${metadata.base_ref_label} .. ${metadata.head_ref_label}`);
      details.appendChild(summary);
      const list = el("ul", "commit-list");
      for (const c of metadata.commits) {
        const li = el("li");
        li.appendChild(el("code", "range-badge", c.short_sha));
        li.appendChild(el("span", null, c.subject));
        li.appendChild(el("span", "muted-label", `(${c.author_name})`));
        list.appendChild(li);
      }
      details.appendChild(list);
      els.commitsDrawer.appendChild(details);
    } else {
      els.commitsDrawer.classList.add("hidden");
    }
  }

  // === Directory Tree ===
  function collectDirPaths(nodes, out = []) {
    for (const node of nodes) {
      if (node.kind === "directory") {
        out.push(node.path);
        collectDirPaths(node.children, out);
      }
    }
    return out;
  }

  function treeNodeMatchesSearch(node, query) {
    if (!query) return true;
    if (node.kind === "file") {
      return node.path.toLowerCase().includes(query);
    }
    return node.children.some((c) => treeNodeMatchesSearch(c, query));
  }

  function renderDirectoryTree() {
    clearNode(els.directoryTree);
    if (!state.diff || !state.diff.tree.length) {
      els.directoryTree.appendChild(el("div", "muted-label", "No changed files."));
      return;
    }

    if (state.dirFilter) {
      els.dirFilterBanner.classList.remove("hidden");
      els.dirFilterLabel.textContent = `Dir: ${state.dirFilter}/`;
    } else {
      els.dirFilterBanner.classList.add("hidden");
    }

    const ul = el("ul", "tree-list");
    renderTreeNodes(state.diff.tree, ul);
    els.directoryTree.appendChild(ul);
  }

  function renderTreeNodes(nodes, container) {
    for (const node of nodes) {
      if (!treeNodeMatchesSearch(node, state.searchQuery)) continue;

      const li = el("li");
      if (node.kind === "directory") {
        const isCollapsed = state.collapsedDirs.has(node.path);
        const row = el("div", "tree-row");
        if (state.dirFilter === node.path) row.classList.add("active-filter");

        const chevron = el("span", "tree-chevron", isCollapsed ? "▸" : "▾");
        chevron.addEventListener("click", (e) => {
          e.stopPropagation();
          if (state.collapsedDirs.has(node.path)) {
            state.collapsedDirs.delete(node.path);
          } else {
            state.collapsedDirs.add(node.path);
          }
          renderDirectoryTree();
        });

        const name = el("span", "tree-name tree-dir-name", `${node.name}/`);
        const counts = el("span", "tree-counts");
        counts.appendChild(el("span", "muted-label", `(${node.file_count})`));
        if (node.additions > 0) counts.appendChild(el("span", "c-add", `+${node.additions}`));
        if (node.deletions > 0) counts.appendChild(el("span", "c-del", `-${node.deletions}`));

        row.appendChild(chevron);
        row.appendChild(name);
        row.appendChild(counts);
        row.title = `Click to filter files under ${node.path}/`;
        row.addEventListener("click", () => {
          state.dirFilter = state.dirFilter === node.path ? null : node.path;
          renderDirectoryTree();
          renderRawDiff();
        });

        li.appendChild(row);
        if (!isCollapsed) {
          const childUl = el("ul", "tree-children");
          renderTreeNodes(node.children, childUl);
          li.appendChild(childUl);
        }
      } else {
        const row = el("div", "tree-row");
        row.appendChild(makeStatusDot(node.status));
        row.appendChild(el("span", "tree-name mono", node.name));
        const counts = el("span", "tree-counts");
        if (node.is_binary) {
          counts.appendChild(el("span", "muted-label", "bin"));
        } else {
          if (node.additions > 0) counts.appendChild(el("span", "c-add", `+${node.additions}`));
          if (node.deletions > 0) counts.appendChild(el("span", "c-del", `-${node.deletions}`));
        }
        row.appendChild(counts);
        row.title = node.path;
        row.addEventListener("click", () => {
          jumpToFile(node.path, null);
        });
        li.appendChild(row);
      }
      container.appendChild(li);
    }
  }

  function makeStatusDot(status) {
    const map = {
      added: "A",
      modified: "M",
      deleted: "D",
      renamed: "R",
      copied: "C",
      binary: "B",
    };
    return el("span", `status-dot status-${status}`, map[status] || "M");
  }

  // === Raw Diff View ===
  function getFilteredFiles() {
    if (!state.diff) return [];
    return state.diff.files.filter((f) => {
      if (state.dirFilter && !f.path.startsWith(`${state.dirFilter}/`)) return false;
      if (state.searchQuery && !f.path.toLowerCase().includes(state.searchQuery)) return false;
      if (state.statusFilter !== "all") {
        if (state.statusFilter === "renamed") {
          if (f.status !== "renamed" && f.status !== "copied") return false;
        } else if (f.status !== state.statusFilter) {
          return false;
        }
      }
      return true;
    });
  }

  function renderRawDiff() {
    clearNode(els.diffFilesContainer);
    if (!state.diff) return;

    const files = getFilteredFiles();
    els.visibleFilesCount.textContent = `Showing ${files.length} of ${state.diff.files.length} files`;

    if (files.length === 0) {
      const empty = el("div", "empty-card");
      empty.appendChild(el("h3", null, "No matching files"));
      empty.appendChild(el("p", null, "Adjust or clear the path, directory, or status filters to see changed files."));
      els.diffFilesContainer.appendChild(empty);
      return;
    }

    for (const file of files) {
      const card = el("article", "file-card");
      card.id = file.id;
      const isCollapsed = state.collapsedFiles.has(file.id);
      if (isCollapsed) card.classList.add("collapsed");

      const header = el("div", "file-card-header");
      const left = el("div", "file-card-left");
      const chevron = el("span", "collapse-chevron", isCollapsed ? "▸" : "▾");
      left.appendChild(chevron);
      left.appendChild(makeStatusDot(file.status));
      left.appendChild(el("span", "file-path-label mono", file.path));

      if ((file.status === "renamed" || file.status === "copied") && file.old_path && file.old_path !== file.path) {
        left.appendChild(el("span", "file-rename-note mono", `(from ${file.old_path})`));
      }

      const right = el("div", "file-card-right");
      if (file.language && file.language !== "text") {
        right.appendChild(el("span", "pill", file.language));
      }
      if (file.is_binary) {
        right.appendChild(el("span", "pill", "binary"));
      } else {
        right.appendChild(el("span", "stat-pill stat-add", `+${file.additions}`));
        right.appendChild(el("span", "stat-pill stat-del", `-${file.deletions}`));
      }

      const askBtn = el("button", "btn btn-ghost btn-xs", "Ask");
      askBtn.type = "button";
      askBtn.title = `Ask a question focused on ${file.path}`;
      askBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        els.askFocusFile.value = file.path;
        switchView("ask");
        els.askInput.focus();
      });
      right.appendChild(askBtn);

      const copyBtn = el("button", "btn btn-ghost btn-xs", "Copy");
      copyBtn.type = "button";
      copyBtn.title = "Copy file path";
      copyBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        if (navigator.clipboard && navigator.clipboard.writeText) {
          navigator.clipboard.writeText(file.path).catch(() => {});
        }
        copyBtn.textContent = "Copied";
        setTimeout(() => {
          copyBtn.textContent = "Copy";
        }, 1200);
      });
      right.appendChild(copyBtn);

      header.appendChild(left);
      header.appendChild(right);
      header.addEventListener("click", () => {
        if (state.collapsedFiles.has(file.id)) {
          state.collapsedFiles.delete(file.id);
          card.classList.remove("collapsed");
          chevron.textContent = "▾";
        } else {
          state.collapsedFiles.add(file.id);
          card.classList.add("collapsed");
          chevron.textContent = "▸";
        }
      });

      const body = el("div", "file-card-body");
      if (file.is_binary) {
        body.appendChild(el("div", "binary-notice", "Binary file changed — textual diff unavailable."));
      } else if (!file.hunks.length) {
        body.appendChild(el("div", "binary-notice", `File ${file.status} with no text content changes.`));
      } else if (state.diffMode === "split") {
        body.appendChild(renderSplitTable(file));
      } else {
        body.appendChild(renderUnifiedTable(file));
      }

      card.appendChild(header);
      card.appendChild(body);
      els.diffFilesContainer.appendChild(card);
    }
  }

  function renderUnifiedTable(file) {
    const table = el("table", "diff-table mono");
    const tbody = el("tbody");

    for (const hunk of file.hunks) {
      const htr = el("tr", "diff-hunk-row");
      const htd = el("td", null, hunk.header);
      htd.colSpan = 4;
      htr.appendChild(htd);
      tbody.appendChild(htr);

      for (const line of hunk.lines) {
        const tr = el("tr", `line-${line.kind}`);
        if (line.old_line !== null) tr.dataset.oldLine = String(line.old_line);
        if (line.new_line !== null) tr.dataset.newLine = String(line.new_line);

        const oldTd = el("td", "diff-ln", line.old_line !== null ? line.old_line : "");
        const newTd = el("td", "diff-ln", line.new_line !== null ? line.new_line : "");
        const sign =
          line.kind === "added"
            ? "+"
            : line.kind === "deleted"
              ? "-"
              : line.kind === "nonewline"
                ? "\\"
                : " ";
        const signTd = el("td", "diff-sign", sign);
        const codeTd = el("td", "diff-code", line.content);

        tr.appendChild(oldTd);
        tr.appendChild(newTd);
        tr.appendChild(signTd);
        tr.appendChild(codeTd);
        tbody.appendChild(tr);
      }
    }

    table.appendChild(tbody);
    return table;
  }

  function renderSplitTable(file) {
    const table = el("table", "diff-table diff-split-table mono");
    const colgroup = el("colgroup");
    for (const cls of ["col-ln", "col-sign", "col-code", "col-ln", "col-sign", "col-code"]) {
      colgroup.appendChild(el("col", cls));
    }
    table.appendChild(colgroup);
    const tbody = el("tbody");

    for (const hunk of file.hunks) {
      const htr = el("tr", "diff-hunk-row");
      const htd = el("td", null, hunk.header);
      htd.colSpan = 6;
      htr.appendChild(htd);
      tbody.appendChild(htr);

      const pairs = pairHunkLinesForSplit(hunk.lines);
      for (const [leftLine, rightLine] of pairs) {
        const tr = el("tr");
        if (leftLine && leftLine.old_line !== null) tr.dataset.oldLine = String(leftLine.old_line);
        if (rightLine && rightLine.new_line !== null) tr.dataset.newLine = String(rightLine.new_line);

        // Left side
        const lLn = el("td", "diff-ln", leftLine && leftLine.old_line !== null ? leftLine.old_line : "");
        const lSign = el("td", "diff-sign", leftLine && leftLine.kind === "deleted" ? "-" : leftLine ? " " : "");
        const lCode = el("td", "diff-code", leftLine ? leftLine.content : "");
        if (leftLine && leftLine.kind === "deleted") {
          lLn.classList.add("cell-deleted-ln");
          lSign.classList.add("cell-deleted");
          lCode.classList.add("cell-deleted");
        }

        // Right side
        const rLn = el("td", "diff-ln split-divider", rightLine && rightLine.new_line !== null ? rightLine.new_line : "");
        const rSign = el("td", "diff-sign", rightLine && rightLine.kind === "added" ? "+" : rightLine ? " " : "");
        const rCode = el("td", "diff-code", rightLine ? rightLine.content : "");
        if (rightLine && rightLine.kind === "added") {
          rLn.classList.add("cell-added-ln");
          rSign.classList.add("cell-added");
          rCode.classList.add("cell-added");
        }

        tr.appendChild(lLn);
        tr.appendChild(lSign);
        tr.appendChild(lCode);
        tr.appendChild(rLn);
        tr.appendChild(rSign);
        tr.appendChild(rCode);
        tbody.appendChild(tr);
      }
    }

    table.appendChild(tbody);
    return table;
  }

  function pairHunkLinesForSplit(lines) {
    const rows = [];
    let i = 0;
    while (i < lines.length) {
      const cur = lines[i];
      if (cur.kind === "context" || cur.kind === "nonewline") {
        rows.push([cur, cur]);
        i += 1;
        continue;
      }
      const dels = [];
      const adds = [];
      while (i < lines.length && lines[i].kind === "deleted") {
        dels.push(lines[i]);
        i += 1;
      }
      while (i < lines.length && lines[i].kind === "added") {
        adds.push(lines[i]);
        i += 1;
      }
      const maxLen = Math.max(dels.length, adds.length);
      for (let k = 0; k < maxLen; k++) {
        rows.push([dels[k] || null, adds[k] || null]);
      }
    }
    return rows;
  }

  // === Dependencies View ===
  function renderDependencies() {
    clearNode(els.depsKpiRow);
    clearNode(els.depsSectionsContainer);
    if (!state.deps) return;

    const kpis = [
      ["Disjoint Sections", state.deps.total_sections],
      ["Coupled Groups", state.deps.coupled_sections],
      ["Standalone Files", state.deps.standalone_sections],
      ["Dependency Edges", state.deps.total_edges],
    ];
    for (const [label, val] of kpis) {
      const card = el("div", "kpi-card");
      card.appendChild(el("div", "kpi-value", val));
      card.appendChild(el("div", "kpi-label", label));
      els.depsKpiRow.appendChild(card);
    }

    const filtered = state.deps.sections.filter((sec) => {
      if (state.depFilter === "all") return true;
      return sec.kind === state.depFilter;
    });

    if (!filtered.length) {
      const empty = el("div", "empty-card");
      empty.appendChild(el("h3", null, "No sections match this filter"));
      empty.appendChild(el("p", null, "Try selecting 'All Sections' to view every disjoint component."));
      els.depsSectionsContainer.appendChild(empty);
      return;
    }

    for (const sec of filtered) {
      const card = el("article", "dep-section-card");
      const isCollapsed = state.collapsedDepSections.has(sec.id);
      if (isCollapsed) card.classList.add("collapsed");

      const header = el("div", "dep-section-header");
      const titleGroup = el("div", "dep-section-title-group");
      const titleLine = el("div", "dep-section-title-line");
      const chevron = el("span", "collapse-chevron", isCollapsed ? "▸" : "▾");
      titleLine.appendChild(chevron);
      titleLine.appendChild(el("span", "pill pill-kind", sec.kind));
      titleLine.appendChild(el("span", "dep-section-title", sec.title));
      titleGroup.appendChild(titleLine);
      titleGroup.appendChild(el("div", "dep-section-summary", sec.summary));

      const right = el("div", "toolbar-right");
      right.appendChild(el("span", "pill", `${sec.files.length} file${sec.files.length === 1 ? "" : "s"}`));
      if (sec.edges.length > 0) {
        right.appendChild(el("span", "pill", `${sec.edges.length} edge${sec.edges.length === 1 ? "" : "s"}`));
      }
      right.appendChild(el("span", "stat-pill stat-add", `+${sec.total_additions}`));
      right.appendChild(el("span", "stat-pill stat-del", `-${sec.total_deletions}`));

      header.appendChild(titleGroup);
      header.appendChild(right);
      header.addEventListener("click", () => {
        if (state.collapsedDepSections.has(sec.id)) {
          state.collapsedDepSections.delete(sec.id);
          card.classList.remove("collapsed");
          chevron.textContent = "▾";
        } else {
          state.collapsedDepSections.add(sec.id);
          card.classList.add("collapsed");
          chevron.textContent = "▸";
        }
      });

      const body = el("div", "dep-section-body");

      // SVG dependency graph for multi-file sections
      if (sec.files.length > 1) {
        const graphWrap = el("div", "dep-graph-wrap");
        graphWrap.appendChild(buildDependencySvg(sec));
        const legend = el("div", "dep-legend");
        legend.appendChild(el("span", null, "Solid blue: import"));
        legend.appendChild(el("span", null, "Solid purple: module decl"));
        legend.appendChild(el("span", null, "Dashed amber: shared symbol"));
        legend.appendChild(el("span", null, "Click any node to open file diff"));
        graphWrap.appendChild(legend);
        body.appendChild(graphWrap);
      }

      // Files in this disjoint section
      const filesGrid = el("div", "dep-files-grid");
      for (const f of sec.files) {
        const chip = createFileLinkChip(f.path, null, `+${f.additions}/-${f.deletions}`);
        if (f.defined_symbols && f.defined_symbols.length) {
          chip.title = `${f.path} — defines: ${f.defined_symbols.join(", ")}`;
        }
        filesGrid.appendChild(chip);
      }
      body.appendChild(filesGrid);

      // Edge explanations
      if (sec.edges.length > 0) {
        const edgesList = el("div", "dep-edges-list");
        for (const edge of sec.edges) {
          const row = el("div", "dep-edge-row");
          row.appendChild(el("span", `edge-kind-pill edge-kind-${edge.kind}`, edge.kind));
          row.appendChild(createFileLinkChip(edge.from, null, null));
          row.appendChild(el("span", "muted-label", "→"));
          row.appendChild(createFileLinkChip(edge.to, null, null));
          row.appendChild(el("span", null, edge.reason));
          if (edge.from_hunks && edge.from_hunks.length) {
            row.appendChild(el("span", "muted-label", `(hunks: ${edge.from_hunks.map((h) => `#${h + 1}`).join(", ")})`));
          }
          edgesList.appendChild(row);
        }
        body.appendChild(edgesList);
      }

      card.appendChild(header);
      card.appendChild(body);
      els.depsSectionsContainer.appendChild(card);
    }
  }

  function buildDependencySvg(sec) {
    // Deterministic layered layout: compute out-degree/in-degree to place consumers on left, providers on right
    const n = sec.files.length;
    const cols = Math.min(3, Math.max(2, Math.ceil(Math.sqrt(n))));
    const nodeW = 210;
    const nodeH = 48;
    const gapX = 95;
    const gapY = 36;
    const padX = 24;
    const padY = 24;

    const inDeg = new Map();
    const outDeg = new Map();
    sec.files.forEach((f) => {
      inDeg.set(f.path, 0);
      outDeg.set(f.path, 0);
    });
    sec.edges.forEach((e) => {
      outDeg.set(e.from, (outDeg.get(e.from) || 0) + 1);
      inDeg.set(e.to, (inDeg.get(e.to) || 0) + 1);
    });

    // Sort nodes so pure consumers appear earlier, core providers later
    const ordered = [...sec.files].sort((a, b) => {
      const scoreA = (inDeg.get(a.path) || 0) - (outDeg.get(a.path) || 0);
      const scoreB = (inDeg.get(b.path) || 0) - (outDeg.get(b.path) || 0);
      if (scoreA !== scoreB) return scoreA - scoreB;
      return a.path.localeCompare(b.path);
    });

    const rows = Math.ceil(n / cols);
    const width = padX * 2 + cols * nodeW + (cols - 1) * gapX;
    const height = padY * 2 + rows * nodeH + (rows - 1) * gapY;

    const svg = svgEl("svg", {
      class: "dep-svg",
      viewBox: `0 0 ${width} ${height}`,
      width,
      height,
      role: "img",
      "aria-label": `Dependency graph for ${sec.title}`,
    });

    const defs = svgEl("defs");
    const markerSpecs = [
      ["arrow-import", "#58a6ff"],
      ["arrow-module", "#bc8cff"],
      ["arrow-symbol", "#d29922"],
    ];
    for (const [id, color] of markerSpecs) {
      const marker = svgEl("marker", {
        id: `${sec.id}-${id}`,
        viewBox: "0 0 10 10",
        refX: 9,
        refY: 5,
        markerWidth: 6,
        markerHeight: 6,
        orient: "auto-start-reverse",
      });
      marker.appendChild(svgEl("path", { d: "M 0 1 L 10 5 L 0 9 z", fill: color }));
      defs.appendChild(marker);
    }
    svg.appendChild(defs);

    const pos = new Map();
    ordered.forEach((f, idx) => {
      const col = idx % cols;
      const row = Math.floor(idx / cols);
      const x = padX + col * (nodeW + gapX);
      const y = padY + row * (nodeH + gapY);
      pos.set(f.path, { x, y, cx: x + nodeW / 2, cy: y + nodeH / 2 });
    });

    // Draw edges behind nodes, curving/offsetting parallel and bidirectional edges
    const dirTotals = new Map();
    for (const edge of sec.edges) {
      const dk = `${edge.from}\0${edge.to}`;
      dirTotals.set(dk, (dirTotals.get(dk) || 0) + 1);
    }
    const dirSeen = new Map();

    for (const edge of sec.edges) {
      const a = pos.get(edge.from);
      const b = pos.get(edge.to);
      if (!a || !b) continue;

      const dx = b.cx - a.cx;
      const dy = b.cy - a.cy;
      let x1 = a.cx;
      let y1 = a.cy;
      let x2 = b.cx;
      let y2 = b.cy;

      if (Math.abs(dx) >= Math.abs(dy)) {
        x1 = dx >= 0 ? a.x + nodeW : a.x;
        x2 = dx >= 0 ? b.x : b.x + nodeW;
      } else {
        y1 = dy >= 0 ? a.y + nodeH : a.y;
        y2 = dy >= 0 ? b.y : b.y + nodeH;
      }

      const dk = `${edge.from}\0${edge.to}`;
      const rk = `${edge.to}\0${edge.from}`;
      const totalSameDir = dirTotals.get(dk) || 1;
      const hasReverse = (dirTotals.get(rk) || 0) > 0;
      const edgeIdx = dirSeen.get(dk) || 0;
      dirSeen.set(dk, edgeIdx + 1);

      const segDx = x2 - x1;
      const segDy = y2 - y1;
      const segLen = Math.hypot(segDx, segDy) || 1;
      // Unit normal perpendicular to edge direction (flips automatically for reverse edges)
      const nx = -segDy / segLen;
      const ny = segDx / segLen;

      let ctrlX;
      let ctrlY;
      if (hasReverse || totalSameDir > 1) {
        const lane = hasReverse
          ? 20 + edgeIdx * 18
          : (edgeIdx - (totalSameDir - 1) / 2) * 24;
        const anchorShift = hasReverse
          ? 5 + edgeIdx * 3
          : (edgeIdx - (totalSameDir - 1) / 2) * 5;
        x1 += nx * anchorShift;
        y1 += ny * anchorShift;
        x2 += nx * anchorShift;
        y2 += ny * anchorShift;
        const mx = (x1 + x2) / 2;
        const my = (y1 + y2) / 2;
        ctrlX = mx + nx * lane;
        ctrlY = my + ny * lane;
      } else {
        const mx = (x1 + x2) / 2;
        const my = (y1 + y2) / 2;
        const curveOffset = Math.abs(dy) < 10 ? -24 : 0;
        ctrlX = mx;
        ctrlY = my + curveOffset;
      }

      const d = `M ${x1.toFixed(1)} ${y1.toFixed(1)} Q ${ctrlX.toFixed(1)} ${ctrlY.toFixed(1)} ${x2.toFixed(1)} ${y2.toFixed(1)}`;

      const path = svgEl("path", {
        d,
        class: `dep-edge-${edge.kind}`,
        "marker-end": `url(#${sec.id}-arrow-${edge.kind})`,
      });
      const title = svgEl("title");
      title.textContent = `${edge.from} → ${edge.to}: ${edge.reason}`;
      path.appendChild(title);
      svg.appendChild(path);
    }

    // Draw nodes
    for (const f of ordered) {
      const p = pos.get(f.path);
      const g = svgEl("g", { class: "dep-node-group" });
      g.addEventListener("click", () => jumpToFile(f.path, null));

      const rect = svgEl("rect", {
        x: p.x,
        y: p.y,
        width: nodeW,
        height: nodeH,
        rx: 7,
        class: "dep-node-rect",
      });
      g.appendChild(rect);

      const base = f.path.split("/").pop() || f.path;
      const displayName = base.length > 24 ? `${base.slice(0, 21)}...` : base;
      const label = svgEl("text", {
        x: p.x + 12,
        y: p.y + 21,
        class: "dep-node-label",
      });
      label.textContent = displayName;
      g.appendChild(label);

      const dir = f.path.includes("/") ? f.path.slice(0, f.path.lastIndexOf("/")) : ".";
      const subText = `${dir.length > 20 ? `...${dir.slice(-17)}` : dir}  +${f.additions}/-${f.deletions}`;
      const sub = svgEl("text", {
        x: p.x + 12,
        y: p.y + 37,
        class: "dep-node-sub",
      });
      sub.textContent = subText;
      g.appendChild(sub);

      const title = svgEl("title");
      title.textContent = `${f.path} (+${f.additions} / -${f.deletions}) — click to view diff`;
      g.appendChild(title);
      svg.appendChild(g);
    }

    return svg;
  }

  // === Summary View ===
  async function generateSummary(force) {
    els.generateSummaryBtn.disabled = true;
    els.generateSummaryBtn.textContent = "Generating...";
    renderSummaryLoading();

    try {
      const res = await apiFetch("/api/summary", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ force: Boolean(force) }),
      });

      if (res.data && res.data.status) {
        state.summary = res.data;
      } else {
        state.summary = {
          status: "error",
          model: state.summary?.model || state.diff?.config?.openai_model || "",
          error: res.data?.error || `HTTP ${res.status}`,
          summary: state.summary?.summary || null,
        };
      }
    } catch (err) {
      state.summary = {
        status: "error",
        model: state.summary?.model || state.diff?.config?.openai_model || "",
        error: err?.message || "Network request failed",
        summary: state.summary?.summary || null,
      };
    } finally {
      renderSummary();
      ensureSummaryPolling();
    }
  }

  function ensureSummaryPolling() {
    if (state.summary && state.summary.status === "loading") {
      if (!state.summaryPollTimer) {
        state.summaryPollTimer = setInterval(async () => {
          try {
            const res = await apiFetch("/api/summary");
            if (res.ok && res.data) {
              state.summary = res.data;
              renderSummary();
              if (state.summary.status !== "loading") {
                clearInterval(state.summaryPollTimer);
                state.summaryPollTimer = null;
              }
            }
          } catch (_) {
            // Keep polling on transient network errors
          }
        }, 1000);
      }
    } else if (state.summaryPollTimer) {
      clearInterval(state.summaryPollTimer);
      state.summaryPollTimer = null;
    }
  }

  function renderSummaryLoading() {
    clearNode(els.summaryContent);
    const card = el("div", "empty-card");
    card.appendChild(el("h3", null, "Generating hierarchical summary..."));
    card.appendChild(el("p", null, "Analyzing commits, directory tree, dependency groups, and diff hunks via the OpenAI-compatible API."));
    els.summaryContent.appendChild(card);
  }

  function renderSummary() {
    clearNode(els.summaryContent);
    if (!state.summary) return;

    els.summaryModelPill.textContent = state.summary.model || "model";
    const status = state.summary.status;

    const showTreeButtons =
      Boolean(state.summary.summary) && status !== "loading" && status !== "not_configured";
    els.summaryExpandAll.classList.toggle("hidden", !showTreeButtons);
    els.summaryCollapseAll.classList.toggle("hidden", !showTreeButtons);

    if (status === "not_configured") {
      els.generateSummaryBtn.disabled = true;
      els.generateSummaryBtn.textContent = "API Not Configured";
      els.tabSummaryBadge.textContent = "off";
      els.tabSummaryBadge.className = "tab-badge";

      const card = el("div", "empty-card");
      card.appendChild(el("h3", null, "OpenAI-Compatible API Not Configured"));
      card.appendChild(
        el(
          "p",
          null,
          "Configure OPENAI_API_KEY (or point OPENAI_BASE_URL at a local OpenAI-compatible server like Ollama, llama.cpp, or vLLM) to generate hierarchical summaries with Functionality and Implementation Strategy sections."
        )
      );
      card.appendChild(
        el(
          "pre",
          "mono",
          "OPENAI_API_KEY=sk-... vdiff HEAD\n# or with a local OpenAI-compatible server:\nOPENAI_BASE_URL=http://127.0.0.1:8080/v1 OPENAI_MODEL=qwen2.5-coder vdiff HEAD"
        )
      );
      els.summaryContent.appendChild(card);
      return;
    }

    if (status === "loading") {
      els.generateSummaryBtn.disabled = true;
      els.generateSummaryBtn.textContent = "Generating...";
      els.tabSummaryBadge.textContent = "...";
      els.tabSummaryBadge.className = "tab-badge tab-badge-run";
      renderSummaryLoading();
      return;
    }

    els.generateSummaryBtn.disabled = false;
    els.generateSummaryBtn.textContent = state.summary.summary ? "Regenerate Summary" : "Generate Summary";

    if (status === "error") {
      els.tabSummaryBadge.textContent = "err";
      els.tabSummaryBadge.className = "tab-badge tab-badge-err";
      const errCard = el("div", "notice-banner notice-error");
      errCard.appendChild(el("strong", null, "Summary generation failed: "));
      errCard.appendChild(document.createTextNode(state.summary.error || "Unknown error"));
      els.summaryContent.appendChild(errCard);
    }

    if (status === "idle" || !state.summary.summary) {
      if (status !== "error") {
        els.tabSummaryBadge.textContent = "AI";
        els.tabSummaryBadge.className = "tab-badge";
      }
      if (status === "idle") {
        const card = el("div", "empty-card");
        card.appendChild(el("h3", null, "Ready to Generate Summary"));
        card.appendChild(
          el(
            "p",
            null,
            "Click 'Generate Summary' to produce a hierarchical overview organized into Functionality and Implementation Strategy sections with clickable file links."
          )
        );
        els.summaryContent.appendChild(card);
      }
      return;
    }

    if (status !== "error") {
      els.tabSummaryBadge.textContent = "ok";
      els.tabSummaryBadge.className = "tab-badge tab-badge-ok";
    }

    const sum = state.summary.summary;
    const overviewCard = el("div", "overview-card");
    overviewCard.appendChild(el("h2", "overview-title", "Overview"));
    overviewCard.appendChild(el("p", null, sum.overview));
    els.summaryContent.appendChild(overviewCard);

    const cols = el("div", "summary-columns");
    cols.appendChild(renderSummaryPillar("Functionality", sum.functionality));
    cols.appendChild(renderSummaryPillar("Implementation Strategy", sum.implementation_strategy));
    els.summaryContent.appendChild(cols);
  }

  function renderSummaryPillar(title, groups) {
    const pillar = el("section", "summary-pillar");
    pillar.appendChild(el("h2", "pillar-heading", title));

    if (!groups || !groups.length) {
      pillar.appendChild(el("p", "muted-label", "No items returned for this section."));
      return pillar;
    }

    for (const group of groups) {
      const wrap = el("div", "summary-tree-group");
      const head = el("div", "summary-node-header");
      const chev = el("span", "collapse-chevron", "▾");
      head.appendChild(chev);
      head.appendChild(el("span", "summary-node-title", group.title));
      head.addEventListener("click", () => {
        const collapsed = wrap.classList.toggle("collapsed");
        chev.textContent = collapsed ? "▸" : "▾";
      });

      const body = el("div", "summary-node-body");
      if (group.summary) {
        body.appendChild(el("p", "summary-text", group.summary));
      }
      if (group.links && group.links.length) {
        body.appendChild(renderLinksRow(group.links));
      }
      if (group.items && group.items.length) {
        for (const item of group.items) {
          body.appendChild(renderSummaryItem(item));
        }
      }

      wrap.appendChild(head);
      wrap.appendChild(body);
      pillar.appendChild(wrap);
    }

    return pillar;
  }

  function renderSummaryItem(item) {
    const box = el("div", "summary-subitem");
    const head = el("div", "summary-subitem-head");
    const chev = el("span", "collapse-chevron", "▾");
    head.appendChild(chev);
    head.appendChild(el("span", null, item.title));
    head.addEventListener("click", () => {
      const collapsed = box.classList.toggle("collapsed");
      chev.textContent = collapsed ? "▸" : "▾";
    });

    const body = el("div", "summary-subitem-body");
    if (item.detail) {
      body.appendChild(el("p", "summary-text", item.detail));
    }
    if (item.links && item.links.length) {
      body.appendChild(renderLinksRow(item.links));
    }
    if (item.children && item.children.length) {
      for (const child of item.children) {
        body.appendChild(renderSummaryItem(child));
      }
    }

    box.appendChild(head);
    box.appendChild(body);
    return box;
  }

  function renderLinksRow(links) {
    const row = el("div", "links-row");
    for (const link of links) {
      row.appendChild(createFileLinkChip(link.path, link.line, link.label));
    }
    return row;
  }

  // === Agent Insights View ===
  async function triggerAgentRun() {
    els.runAgentBtn.disabled = true;
    try {
      const res = await apiFetch("/api/agent-insights/run", { method: "POST" });
      if (res.ok && res.data) {
        state.agent = res.data;
      } else {
        state.agent = {
          ...(state.agent || {}),
          status: "failed",
          error: res.data?.error || `HTTP ${res.status}`,
        };
      }
    } catch (err) {
      state.agent = {
        ...(state.agent || {}),
        status: "failed",
        error: err?.message || "Network request failed",
      };
    } finally {
      renderAgentInsights();
      ensureAgentPolling();
    }
  }

  function ensureAgentPolling() {
    if (state.agent && state.agent.status === "running") {
      if (!state.agentPollTimer) {
        state.agentPollTimer = setInterval(async () => {
          try {
            const res = await apiFetch("/api/agent-insights");
            if (res.ok && res.data) {
              state.agent = res.data;
              renderAgentInsights();
              if (state.agent.status !== "running") {
                clearInterval(state.agentPollTimer);
                state.agentPollTimer = null;
              }
            }
          } catch (_) {
            // Keep polling on transient network errors
          }
        }, 1500);
      }
    } else if (state.agentPollTimer) {
      clearInterval(state.agentPollTimer);
      state.agentPollTimer = null;
    }
  }

  function renderAgentInsights() {
    clearNode(els.agentContent);
    if (!state.agent) return;

    const status = state.agent.status;
    els.agentKindPill.textContent = state.agent.agent ? `agent: ${state.agent.agent}` : "no agent";
    els.agentStatusPill.textContent = status.replace("_", " ");

    // Update nav tab badge
    if (status === "not_configured") {
      els.tabAgentBadge.textContent = "off";
      els.tabAgentBadge.className = "tab-badge";
      els.runAgentBtn.disabled = true;
      els.runAgentBtn.textContent = "Not Configured";
      els.agentSeverityFilters.classList.add("hidden");

      const card = el("div", "empty-card");
      card.appendChild(el("h3", null, "No Coding Agent Configured"));
      card.appendChild(
        el("p", null, "Pass --agent agy or --agent pi when starting vdiff to run a coding agent on this diff.")
      );
      card.appendChild(el("pre", "mono", "vdiff HEAD --agent agy\n# or:\nvdiff HEAD --agent pi"));
      els.agentContent.appendChild(card);
      return;
    }

    if (status === "running") {
      els.tabAgentBadge.textContent = "running";
      els.tabAgentBadge.className = "tab-badge tab-badge-run";
      els.runAgentBtn.disabled = true;
      els.runAgentBtn.textContent = "Running...";
      els.agentSeverityFilters.classList.add("hidden");

      const card = el("div", "empty-card");
      card.appendChild(el("h3", null, `Running ${state.agent.agent}...`));
      card.appendChild(el("p", null, "The coding agent is inspecting the diff in the background. Results will appear here automatically."));
      els.agentContent.appendChild(card);
      return;
    }

    els.runAgentBtn.disabled = false;
    els.runAgentBtn.textContent = state.agent.report ? "Re-run Agent" : "Run Agent";

    if (status === "failed") {
      els.tabAgentBadge.textContent = "err";
      els.tabAgentBadge.className = "tab-badge tab-badge-err";
      const errCard = el("div", "notice-banner notice-error");
      errCard.appendChild(el("strong", null, "Agent run failed: "));
      errCard.appendChild(document.createTextNode(state.agent.error || "Unknown error"));
      els.agentContent.appendChild(errCard);
    } else if (status === "idle") {
      els.tabAgentBadge.textContent = state.agent.agent || "ready";
      els.tabAgentBadge.className = "tab-badge";
      els.agentSeverityFilters.classList.add("hidden");
      const card = el("div", "empty-card");
      card.appendChild(el("h3", null, `Ready to Run ${state.agent.agent}`));
      card.appendChild(el("p", null, "Click 'Run Agent' to analyze this diff for bugs, risks, architectural issues, and suggestions."));
      els.agentContent.appendChild(card);
      return;
    }

    const report = state.agent.report;
    if (!report) {
      els.agentSeverityFilters.classList.add("hidden");
      return;
    }

    if (status !== "failed") {
      els.tabAgentBadge.textContent = String(report.insights.length);
      els.tabAgentBadge.className = "tab-badge tab-badge-ok";
    }
    els.agentSeverityFilters.classList.remove("hidden");

    const overviewCard = el("div", "overview-card");
    overviewCard.appendChild(el("h2", "overview-title", `${report.agent} Overview`));
    overviewCard.appendChild(el("p", null, report.overview));
    els.agentContent.appendChild(overviewCard);

    const insights = report.insights.filter((ins) => {
      if (state.agentSeverityFilter === "all") return true;
      return ins.severity === state.agentSeverityFilter;
    });

    if (!insights.length) {
      els.agentContent.appendChild(el("div", "empty-card", "No insights match the selected severity filter."));
    } else {
      for (const ins of insights) {
        const card = el("article", "insight-card");
        const head = el("div", "insight-header");
        head.appendChild(el("span", `sev-pill sev-${ins.severity}`, ins.severity));
        head.appendChild(el("span", "pill", ins.category));
        head.appendChild(el("span", "insight-title", ins.title));
        card.appendChild(head);

        const body = el("div", "chat-body");
        renderSafeMarkdown(body, ins.explanation);
        card.appendChild(body);

        if (ins.file) {
          const row = el("div", "links-row");
          row.appendChild(createFileLinkChip(ins.file, ins.line, null));
          card.appendChild(row);
        }
        els.agentContent.appendChild(card);
      }
    }

    if (report.raw_output) {
      const details = el("details", "raw-output-details");
      details.appendChild(el("summary", null, "Raw Agent Output"));
      details.appendChild(el("pre", "raw-output-pre mono", report.raw_output));
      els.agentContent.appendChild(details);
    }
  }

  // === Ask a Question View ===
  function populateAskFiles() {
    if (!state.diff) return;
    while (els.askFocusFile.options.length > 1) {
      els.askFocusFile.remove(1);
    }
    for (const f of state.diff.files) {
      const opt = document.createElement("option");
      opt.value = f.path;
      opt.textContent = `${f.path} (+${f.additions}/-${f.deletions})`;
      els.askFocusFile.appendChild(opt);
    }
  }

  function renderAskChrome() {
    const configured = Boolean(state.diff?.config?.openai_configured);
    const model = state.diff?.config?.openai_model || "";
    els.askModelHint.textContent = configured ? `Model: ${model}` : "OpenAI-compatible API not configured";
    els.askSubmitBtn.disabled = !configured;
    els.askInput.disabled = !configured;

    if (!configured) {
      els.askNotice.className = "notice-banner notice-warn";
      els.askNotice.textContent =
        "Set OPENAI_API_KEY (or configure a custom OPENAI_BASE_URL for local OpenAI-compatible servers) and restart vdiff to use Ask a Question.";
    } else {
      els.askNotice.className = "notice-banner hidden";
      els.askNotice.textContent = "";
    }
    renderAskMessages();
  }

  function renderAskMessages() {
    clearNode(els.askMessages);
    if (!state.chatMessages.length) {
      const empty = el("div", "empty-card");
      empty.appendChild(el("h3", null, "Ask anything about this diff"));
      empty.appendChild(
        el("p", null, "Pick a starter question above or type your own below. You can optionally narrow focus to a single file.")
      );
      els.askMessages.appendChild(empty);
      return;
    }

    for (const msg of state.chatMessages) {
      const card = el("div", `chat-msg chat-msg-${msg.role}`);
      card.appendChild(el("div", "chat-role", msg.role === "user" ? "You" : `Assistant (${msg.model || "LLM"})`));
      const body = el("div", "chat-body");
      if (msg.role === "user") {
        body.appendChild(el("p", null, msg.content));
      } else {
        renderSafeMarkdown(body, msg.content);
      }
      card.appendChild(body);

      if (msg.references && msg.references.length) {
        const refs = el("div", "chat-refs");
        refs.appendChild(el("span", "muted-label", "Referenced files:"));
        for (const r of msg.references) {
          refs.appendChild(createFileLinkChip(r.path, r.line, r.label));
        }
        card.appendChild(refs);
      }

      els.askMessages.appendChild(card);
    }

    if (state.askBusy) {
      const loading = el("div", "chat-msg chat-msg-assistant");
      loading.appendChild(el("div", "chat-role", "Assistant"));
      loading.appendChild(el("div", "muted-label", "Thinking..."));
      els.askMessages.appendChild(loading);
    }
  }

  async function submitQuestion() {
    if (state.askBusy) return;
    const question = els.askInput.value.trim();
    if (!question) return;

    const focusFile = els.askFocusFile.value || null;
    const history = state.chatMessages
      .filter((m) => m.model !== "error")
      .map((m) => ({ role: m.role, content: m.content }));

    state.chatMessages.push({ role: "user", content: focusFile ? `[${focusFile}] ${question}` : question });
    els.askInput.value = "";
    state.askBusy = true;
    els.askSubmitBtn.disabled = true;
    renderAskMessages();

    try {
      const res = await apiFetch("/api/ask", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          question,
          history,
          focus_file: focusFile,
        }),
      });

      if (res.ok && res.data) {
        state.chatMessages.push({
          role: "assistant",
          content: res.data.answer || "",
          references: res.data.references || [],
          model: res.data.model || "",
        });
      } else {
        state.chatMessages.push({
          role: "assistant",
          content: `Error: ${res.data?.error || `HTTP ${res.status}`}`,
          references: [],
          model: "error",
        });
      }
    } catch (err) {
      state.chatMessages.push({
        role: "assistant",
        content: `Error: ${err?.message || "Network request failed"}`,
        references: [],
        model: "error",
      });
    } finally {
      state.askBusy = false;
      els.askSubmitBtn.disabled = !state.diff?.config?.openai_configured;
      renderAskMessages();
      els.askMessages.lastElementChild?.scrollIntoView({ behavior: "smooth", block: "nearest" });
    }
  }

  // === Strict XSS-Safe Markdown Renderer (pure DOM, zero innerHTML) ===
  function renderSafeMarkdown(container, text) {
    const lines = String(text || "").split(/\r?\n/);
    let i = 0;
    while (i < lines.length) {
      const line = lines[i];

      // Fenced code block
      if (line.trim().startsWith("```")) {
        i += 1;
        const codeLines = [];
        while (i < lines.length && !lines[i].trim().startsWith("```")) {
          codeLines.push(lines[i]);
          i += 1;
        }
        if (i < lines.length) i += 1;
        const pre = el("pre");
        pre.appendChild(el("code", "mono", codeLines.join("\n")));
        container.appendChild(pre);
        continue;
      }

      // Blank line
      if (!line.trim()) {
        i += 1;
        continue;
      }

      // Headings
      const headingMatch = line.match(/^(#{1,4})\s+(.+)$/);
      if (headingMatch) {
        const h = el("h4");
        appendInlineMarkdown(h, headingMatch[2]);
        container.appendChild(h);
        i += 1;
        continue;
      }

      // Unordered list
      if (/^\s*[-*]\s+/.test(line)) {
        const ul = el("ul");
        while (i < lines.length && /^\s*[-*]\s+/.test(lines[i])) {
          const li = el("li");
          appendInlineMarkdown(li, lines[i].replace(/^\s*[-*]\s+/, ""));
          ul.appendChild(li);
          i += 1;
        }
        container.appendChild(ul);
        continue;
      }

      // Paragraph
      const paraLines = [];
      while (
        i < lines.length &&
        lines[i].trim() &&
        !lines[i].trim().startsWith("```") &&
        !/^(#{1,4})\s+/.test(lines[i]) &&
        !/^\s*[-*]\s+/.test(lines[i])
      ) {
        paraLines.push(lines[i]);
        i += 1;
      }
      const p = el("p");
      appendInlineMarkdown(p, paraLines.join(" "));
      container.appendChild(p);
    }
  }

  function appendInlineMarkdown(parent, text) {
    // Parse `code` and **bold** safely using pure text nodes + whitelisted elements
    const tokenRegex = /(`[^`]+`|\*\*[^*]+\*\*)/g;
    let lastIndex = 0;
    let match;
    while ((match = tokenRegex.exec(text)) !== null) {
      if (match.index > lastIndex) {
        parent.appendChild(document.createTextNode(text.slice(lastIndex, match.index)));
      }
      const token = match[0];
      if (token.startsWith("`") && token.endsWith("`")) {
        parent.appendChild(el("code", "mono", token.slice(1, -1)));
      } else if (token.startsWith("**") && token.endsWith("**")) {
        parent.appendChild(el("strong", null, token.slice(2, -2)));
      }
      lastIndex = match.index + token.length;
    }
    if (lastIndex < text.length) {
      parent.appendChild(document.createTextNode(text.slice(lastIndex)));
    }
  }

  // === Boot ===
  document.addEventListener("DOMContentLoaded", () => {
    cacheElements();
    initTheme();
    bindEvents();
    loadAll();
  });
})();
