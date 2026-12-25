const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const GB = 1024 ** 3;

const ICON_FOLDER = `
<svg class="entry-ico" viewBox="0 0 20 20" fill="none">
  <path d="M2.5 6.2A2.2 2.2 0 0 1 4.7 4h3.2c.5 0 .97.23 1.28.62l.82 1.03c.2.25.5.4.82.4h4.48a2.2 2.2 0 0 1 2.2 2.2v6.05a2.2 2.2 0 0 1-2.2 2.2H4.7a2.2 2.2 0 0 1-2.2-2.2V6.2Z" fill="#bae6fd" stroke="#3898ff" stroke-width="1.3"/>
</svg>`;

const ICON_FILE = `
<svg class="entry-ico" viewBox="0 0 20 20" fill="none">
  <path d="M5.5 3h5.6L15 6.9V15.5A1.5 1.5 0 0 1 13.5 17h-8A1.5 1.5 0 0 1 4 15.5v-11A1.5 1.5 0 0 1 5.5 3Z" fill="#f0f9ff" stroke="#60a5fa" stroke-width="1.3"/>
  <path d="M11 3v4h4" stroke="#60a5fa" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round"/>
</svg>`;

function formatBytes(num) {
  if (num < 0 || Number.isNaN(num)) return "-";
  let val = Number(num);
  for (const unit of ["B", "KB", "MB", "GB", "TB"]) {
    if (val < 1024) {
      return unit === "B" ? `${Math.round(val)} B` : `${val.toFixed(1)} ${unit}`;
    }
    val /= 1024;
  }
  return `${val.toFixed(1)} PB`;
}

const ALLOWED_STATUS_KINDS = new Set(["folder", "local", "cloud", "api"]);

function escapeHtml(str) {
  return String(str)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function createEntryIcon(isDir) {
  const tpl = document.createElement("template");
  tpl.innerHTML = (isDir ? ICON_FOLDER : ICON_FILE).trim();
  return tpl.content.firstElementChild;
}

function createEl(tag, className, text) {
  const el = document.createElement(tag);
  if (className) el.className = className;
  if (text !== undefined) el.textContent = String(text);
  return el;
}

function showToast(message, kind = "info") {
  const stack = document.getElementById("toast-stack");
  const el = document.createElement("div");
  el.className = `toast ${kind}`;
  el.textContent = message;
  stack.appendChild(el);
  setTimeout(() => {
    el.style.opacity = "0";
    el.style.transform = "translateY(-6px)";
    el.style.transition = "all 0.2s ease";
    setTimeout(() => el.remove(), 220);
  }, 3200);
}

function showConfirm(title, message) {
  return new Promise((resolve) => {
    const backdrop = document.getElementById("confirm-backdrop");
    document.getElementById("confirm-title").textContent = title;
    document.getElementById("confirm-message").textContent = message;
    backdrop.classList.remove("hidden");

    const yesBtn = document.getElementById("confirm-yes");
    const noBtn = document.getElementById("confirm-no");

    const cleanup = (ans) => {
      backdrop.classList.add("hidden");
      yesBtn.removeEventListener("click", onYes);
      noBtn.removeEventListener("click", onNo);
      document.removeEventListener("keydown", onKey);
      resolve(ans);
    };
    const onYes = () => cleanup(true);
    const onNo = () => cleanup(false);
    const onKey = (ev) => {
      if (ev.key === "Escape") onNo();
    };

    yesBtn.addEventListener("click", onYes);
    noBtn.addEventListener("click", onNo);
    document.addEventListener("keydown", onKey);
  });
}

function showPrompt(title, message, defaultValue = "") {
  return new Promise((resolve) => {
    const backdrop = document.getElementById("prompt-backdrop");
    const input = document.getElementById("prompt-input");
    document.getElementById("prompt-title").textContent = title;
    document.getElementById("prompt-message").textContent = message;
    input.value = defaultValue;
    backdrop.classList.remove("hidden");
    input.focus();
    input.select();

    const okBtn = document.getElementById("prompt-ok");
    const cancelBtn = document.getElementById("prompt-cancel");

    const cleanup = (val) => {
      backdrop.classList.add("hidden");
      okBtn.removeEventListener("click", onOk);
      cancelBtn.removeEventListener("click", onCancel);
      input.removeEventListener("keydown", onKey);
      resolve(val);
    };
    const onOk = () => cleanup(input.value);
    const onCancel = () => cleanup(null);
    const onKey = (ev) => {
      if (ev.key === "Enter") onOk();
      else if (ev.key === "Escape") onCancel();
    };

    okBtn.addEventListener("click", onOk);
    cancelBtn.addEventListener("click", onCancel);
    input.addEventListener("keydown", onKey);
  });
}

function nowTimeTag() {
  const d = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  return `[${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}]`;
}

function appendLogLine(container, msg) {
  const line = document.createElement("div");
  line.className = "log-line";
  if (msg.includes("✅") || msg.includes("✓")) line.classList.add("ok");
  else if (msg.includes("❌")) line.classList.add("err");
  else if (msg.includes("🛡️")) line.classList.add("shield");
  else if (msg.includes("⚠️") || msg.includes("⏹")) line.classList.add("warn");
  else if (msg.includes("✨")) line.classList.add("fix");
  else if (msg.includes("🔒") || msg.includes("🧹") || msg.includes("🔍") || msg.includes("🧠")) line.classList.add("gate");
  line.textContent = `${nowTimeTag()} ${msg}`;
  container.appendChild(line);
  container.scrollTop = container.scrollHeight;
}

class CloudPaneController {
  constructor(side) {
    this.side = side;
    this.endpoints = [];
    this.currentEndpoint = null;
    this.currentPath = "";
    this.entries = [];
    this.filteredEntries = [];
    this.selectedPaths = new Set();
    this.lastClickedIdx = null;
    this.loadingToken = 0;
    this.sizeCalcToken = 0;
    this.dstRefreshTimer = null;

    this.selectEl = document.getElementById(`${side}-endpoint`);
    this.upBtn = document.getElementById(`${side}-up`);
    this.refreshBtn = document.getElementById(`${side}-refresh`);
    this.finderBtn = document.getElementById(`${side}-finder`);
    this.crumbsEl = document.getElementById(`${side}-breadcrumbs`);
    this.filterEl = document.getElementById(`${side}-filter`);
    this.selectAllEl = document.getElementById(`${side}-select-all`);
    this.listEl = document.getElementById(`${side}-list`);
    this.summaryEl = document.getElementById(`${side}-summary`);
    this.selectedInfoEl = document.getElementById(`${side}-selected-info`);
    this.calcSizeBtn = document.getElementById(`${side}-calc-size`);
    this.mkdirBtn = document.getElementById(`${side}-mkdir`);
    this.renameBtn = document.getElementById(`${side}-rename`);
    this.deleteBtn = document.getElementById(`${side}-delete`);

    this.selectEl.addEventListener("change", () => this.onEndpointChange());
    this.upBtn.addEventListener("click", () => this.goUp());
    this.refreshBtn.addEventListener("click", () => this.refresh());
    this.finderBtn.addEventListener("click", () => this.openFinder());
    this.filterEl.addEventListener("input", () => this.renderList());
    this.selectAllEl.addEventListener("change", () => this.toggleSelectAll());
    this.calcSizeBtn.addEventListener("click", () => this.calculateSelectedSize());
    this.mkdirBtn.addEventListener("click", () => this.createFolderInCurrent());
    this.renameBtn.addEventListener("click", () => this.renameSelectedItem());
    this.deleteBtn.addEventListener("click", () => this.deleteSelectedItems());
  }

  async reloadEndpoints(endpoints, preferProvider = null) {
    const prevKey = this.currentEndpoint ? this.currentEndpoint.key : null;
    const prevProvider = preferProvider || (this.currentEndpoint ? this.currentEndpoint.provider : null);

    this.endpoints = endpoints;
    this.selectEl.innerHTML = "";

    let targetIdx = 0;
    let keyMatched = false;
    let provMatched = false;

    endpoints.forEach((ep, i) => {
      const opt = document.createElement("option");
      opt.value = String(i);
      opt.textContent = ep.label;
      this.selectEl.appendChild(opt);
      if (prevKey && ep.key === prevKey) {
        targetIdx = i;
        keyMatched = true;
      } else if (!keyMatched && !provMatched && prevProvider && ep.provider === prevProvider) {
        targetIdx = i;
        provMatched = true;
      }
    });

    if (endpoints.length > 0) {
      this.selectEl.selectedIndex = targetIdx;
      this.currentEndpoint = endpoints[targetIdx];
      this.selectEl.title = this.currentEndpoint.detail_name
        ? `${this.currentEndpoint.detail_name} (${this.currentEndpoint.fs})`
        : this.currentEndpoint.label;
      this.currentPath = "";
      this.finderBtn.disabled = !this.currentEndpoint.is_local_bridge;
      await this.refresh();
    } else {
      this.currentEndpoint = null;
      this.selectEl.title = "";
      this.finderBtn.disabled = true;
      this.entries = [];
      this.renderList();
    }
    if (typeof updateSafetyBadge === "function") updateSafetyBadge();
  }

  async onEndpointChange() {
    const idx = Number(this.selectEl.value);
    const ep = this.endpoints[idx];
    if (!ep) return;
    this.currentEndpoint = ep;
    this.selectEl.title = ep.detail_name ? `${ep.detail_name} (${ep.fs})` : ep.label;
    this.currentPath = "";
    this.filterEl.value = "";
    this.finderBtn.disabled = !ep.is_local_bridge;
    await this.refresh();
    if (typeof updateSafetyBadge === "function") updateSafetyBadge();
    if (typeof scheduleAdaptiveGuardPreview === "function") scheduleAdaptiveGuardPreview();
  }

  async goUp() {
    if (!this.currentPath) return;
    const parts = this.currentPath.split("/").filter(Boolean);
    parts.pop();
    this.currentPath = parts.join("/");
    this.filterEl.value = "";
    await this.refresh();
  }

  async navigateTo(path) {
    this.currentPath = path;
    this.filterEl.value = "";
    await this.refresh();
  }

  async openFinder() {
    const ep = this.currentEndpoint;
    if (!ep || !ep.is_local_bridge || !ep.local_root) return;
    const target = this.currentPath ? `${ep.local_root}/${this.currentPath}` : ep.local_root;
    try {
      await invoke("open_in_finder", { path: target });
    } catch (e) {
      showToast(`Finder 열기 실패: ${e}`, "err");
    }
  }

  renderBreadcrumbs() {
    this.crumbsEl.innerHTML = "";
    const rootBtn = document.createElement("button");
    rootBtn.className = `crumb ${this.currentPath === "" ? "current" : ""}`;
    rootBtn.textContent = "루트";
    rootBtn.addEventListener("click", () => this.navigateTo(""));
    this.crumbsEl.appendChild(rootBtn);

    const parts = this.currentPath.split("/").filter(Boolean);
    parts.forEach((seg, idx) => {
      const sep = document.createElement("span");
      sep.className = "crumb-sep";
      sep.textContent = "/";
      this.crumbsEl.appendChild(sep);

      const target = parts.slice(0, idx + 1).join("/");
      const btn = document.createElement("button");
      btn.className = `crumb ${idx === parts.length - 1 ? "current" : ""}`;
      btn.textContent = seg;
      btn.addEventListener("click", () => this.navigateTo(target));
      this.crumbsEl.appendChild(btn);
    });
    this.crumbsEl.scrollLeft = this.crumbsEl.scrollWidth;
  }

  scheduleQuietRefresh(delayMs = 400) {
    if (this.dstRefreshTimer) return;
    this.dstRefreshTimer = setTimeout(() => {
      this.dstRefreshTimer = null;
      this.refreshQuiet();
    }, delayMs);
  }

  async refreshQuiet() {
    if (!this.currentEndpoint) return;
    const myToken = ++this.loadingToken;
    const showHidden = Boolean(document.getElementById("chk-show-hidden")?.checked);
    try {
      const entries = await invoke("list_directory", {
        fs: this.currentEndpoint.fs,
        remote: this.currentPath,
        isLocalBridge: this.currentEndpoint.is_local_bridge,
        localRoot: this.currentEndpoint.local_root,
        showHidden,
      });
      if (myToken !== this.loadingToken) return;
      const validPaths = new Set(entries.map((e) => e.rel_path));
      for (const p of Array.from(this.selectedPaths)) {
        if (!validPaths.has(p)) this.selectedPaths.delete(p);
      }
      this.entries = entries;
      this.renderList();
    } catch (_) {
      // 조용한 갱신 실패는 기존 목록 유지
    }
  }

  async refresh() {
    if (!this.currentEndpoint) return;
    const myToken = ++this.loadingToken;
    const showHidden = Boolean(document.getElementById("chk-show-hidden")?.checked);
    this.selectedPaths.clear();
    this.lastClickedIdx = null;
    this.selectAllEl.checked = false;
    this.renderBreadcrumbs();
    this.upBtn.disabled = this.currentPath === "";

    this.listEl.innerHTML = `
      <div class="shimmer-list">
        <div class="shimmer-row"></div>
        <div class="shimmer-row"></div>
        <div class="shimmer-row"></div>
        <div class="shimmer-row"></div>
        <div class="shimmer-row"></div>
      </div>`;
    this.summaryEl.textContent = "불러오는 중...";
    this.updateSelectionSummary();

    try {
      const entries = await invoke("list_directory", {
        fs: this.currentEndpoint.fs,
        remote: this.currentPath,
        isLocalBridge: this.currentEndpoint.is_local_bridge,
        localRoot: this.currentEndpoint.local_root,
        showHidden,
      });
      if (myToken !== this.loadingToken) return;
      this.entries = entries;
      this.renderList();
    } catch (e) {
      if (myToken !== this.loadingToken) return;
      this.entries = [];
      this.filteredEntries = [];
      const placeholder = createEl("div", "pane-placeholder error");
      placeholder.appendChild(createEl("strong", "", "불러오기 실패"));
      placeholder.appendChild(createEl("span", "", String(e)));
      this.listEl.replaceChildren(placeholder);
      this.summaryEl.textContent = "연결 확인 필요";
      this.updateSelectionSummary();
    }
  }

  renderList() {
    const q = this.filterEl.value.trim().toLowerCase();
    this.filteredEntries = q
      ? this.entries.filter((e) => e.name.toLowerCase().includes(q))
      : this.entries;

    if (this.filteredEntries.length === 0) {
      const placeholder = createEl("div", "pane-placeholder");
      placeholder.appendChild(
        createEl("span", "", q ? "검색 결과가 없습니다." : "이 폴더가 비어 있습니다.")
      );
      this.listEl.replaceChildren(placeholder);
      // 항목 10: 검색 결과가 0건일 때도 '검색 0개 / 전체 N개'로 일관 표시
      this.summaryEl.textContent = q
        ? `검색 0개 / 전체 ${this.entries.length}개`
        : `항목 ${this.entries.length}개`;
      this.updateSelectionSummary();
      return;
    }

    const frag = document.createDocumentFragment();
    this.filteredEntries.forEach((entry, idx) => {
      const row = document.createElement("div");
      const isSel = this.selectedPaths.has(entry.rel_path);
      row.className = `file-row ${entry.is_dir ? "is-dir" : ""} ${entry.is_hidden ? "is-hidden" : ""} ${isSel ? "selected" : ""}`;
      row.dataset.index = String(idx);

      // S-04: 신뢰할 수 없는 클라우드 파일명은 innerHTML 대신 안전한 DOM API(textContent)로만 렌더링
      const cbLabel = createEl("label", "cb-wrap");
      const cb = document.createElement("input");
      cb.type = "checkbox";
      cb.checked = isSel;
      cbLabel.append(cb, createEl("span", "cb-box"));

      const nameCell = createEl("div", "file-name-cell");
      nameCell.appendChild(createEntryIcon(entry.is_dir));
      const hasReplacement = entry.name.includes("\uFFFD");
      const displayName = hasReplacement ? `${entry.name} (이름을 읽을 수 없음)` : entry.name;
      const nameSpan = createEl("span", "entry-name", displayName);
      nameSpan.title = String(entry.name);
      nameCell.appendChild(nameSpan);

      // 항목 12: 보정 예정 옆에 전송 후 고쳐질 이름을 목록에서 바로 표시
      if (entry.needs_name_fix) {
        const fixLabel = entry.fixed_name
          ? `✨ 보정 예정 → ${entry.fixed_name}`
          : "✨ 보정 예정";
        const fixTag = createEl("span", "fix-tag", fixLabel);
        fixTag.title = `전송 시 자동 보정: ${entry.name} → ${entry.fixed_name || ""} (${entry.fix_reason || ""})`;
        nameCell.appendChild(fixTag);
      }

      if (entry.is_dir) {
        const openBtn = createEl("button", "dir-open-btn", "열기 ›");
        openBtn.type = "button";
        openBtn.title = "폴더 열기 (또는 폴더 행 더블클릭)";
        openBtn.addEventListener("click", (ev) => {
          ev.stopPropagation();
          this.navigateTo(entry.rel_path);
        });
        openBtn.addEventListener("dblclick", (ev) => ev.stopPropagation());
        nameCell.appendChild(openBtn);
      }

      const sizeSpan = createEl("span", "entry-size", entry.is_dir ? "-" : formatBytes(entry.size));
      if (entry.is_dir) {
        sizeSpan.title = "폴더 총 용량은 API 속도·할당량 보호를 위해 생략되며, 폴더 선택 후 '용량 계산'으로 확인할 수 있습니다.";
      }
      const safeKind = ALLOWED_STATUS_KINDS.has(entry.status_kind) ? entry.status_kind : "api";
      const statusSpan = createEl("span", `status-pill ${safeKind}`, entry.status_label);
      if (entry.status_tooltip) {
        statusSpan.title = entry.status_tooltip;
      }

      row.append(cbLabel, nameCell, sizeSpan, statusSpan);

      // 체크박스 영역은 행 클릭/더블클릭으로 전파되지 않도록 차단해 토글·다중선택이 정확히 동작하게 처리
      let cbShiftHeld = false;
      cbLabel.addEventListener("pointerdown", (ev) => {
        cbShiftHeld = ev.shiftKey;
      });
      cbLabel.addEventListener("click", (ev) => {
        ev.stopPropagation();
      });
      cbLabel.addEventListener("dblclick", (ev) => {
        ev.stopPropagation();
      });
      cb.addEventListener("change", () => {
        if (cbShiftHeld && this.lastClickedIdx !== null) {
          const [start, end] = [Math.min(this.lastClickedIdx, idx), Math.max(this.lastClickedIdx, idx)];
          for (let i = start; i <= end; i++) {
            const rel = this.filteredEntries[i].rel_path;
            if (cb.checked) this.selectedPaths.add(rel);
            else this.selectedPaths.delete(rel);
          }
        } else if (cb.checked) {
          this.selectedPaths.add(entry.rel_path);
        } else {
          this.selectedPaths.delete(entry.rel_path);
        }
        cbShiftHeld = false;
        this.lastClickedIdx = idx;
        this.syncRowSelectionUI();
      });

      row.addEventListener("click", (ev) => {
        if (ev.shiftKey && this.lastClickedIdx !== null) {
          const [start, end] = [Math.min(this.lastClickedIdx, idx), Math.max(this.lastClickedIdx, idx)];
          for (let i = start; i <= end; i++) {
            this.selectedPaths.add(this.filteredEntries[i].rel_path);
          }
        } else if (ev.metaKey || ev.ctrlKey) {
          if (this.selectedPaths.has(entry.rel_path)) this.selectedPaths.delete(entry.rel_path);
          else this.selectedPaths.add(entry.rel_path);
        } else {
          this.selectedPaths.clear();
          this.selectedPaths.add(entry.rel_path);
        }
        this.lastClickedIdx = idx;
        this.syncRowSelectionUI();
      });

      row.addEventListener("dblclick", (ev) => {
        if (ev.target && ev.target.closest(".cb-wrap")) return;
        if (entry.is_dir) {
          this.navigateTo(entry.rel_path);
        }
      });

      frag.appendChild(row);
    });

    this.listEl.innerHTML = "";
    this.listEl.appendChild(frag);
    this.summaryEl.textContent = q
      ? `검색 ${this.filteredEntries.length}개 / 전체 ${this.entries.length}개`
      : `항목 ${this.entries.length}개`;
    this.updateSelectionSummary();
  }

  toggleSelectAll() {
    if (this.selectAllEl.checked) {
      this.filteredEntries.forEach((e) => this.selectedPaths.add(e.rel_path));
    } else {
      this.filteredEntries.forEach((e) => this.selectedPaths.delete(e.rel_path));
    }
    this.syncRowSelectionUI();
  }

  syncRowSelectionUI() {
    const rows = this.listEl.querySelectorAll(".file-row");
    rows.forEach((row) => {
      const idx = Number(row.dataset.index);
      const entry = this.filteredEntries[idx];
      if (!entry) return;
      const sel = this.selectedPaths.has(entry.rel_path);
      row.classList.toggle("selected", sel);
      const cb = row.querySelector('input[type="checkbox"]');
      if (cb) cb.checked = sel;
    });
    this.selectAllEl.checked =
      this.filteredEntries.length > 0 &&
      this.filteredEntries.every((e) => this.selectedPaths.has(e.rel_path));
    this.updateSelectionSummary();
  }

  updateSelectionSummary() {
    this.sizeCalcToken += 1;
    const selected = this.getSelectedItems();
    this.renameBtn.disabled = isTransferring || selected.length !== 1;
    this.deleteBtn.disabled = isTransferring || selected.length === 0;
    this.mkdirBtn.disabled = isTransferring || !this.currentEndpoint;

    if (selected.length === 0) {
      this.selectedInfoEl.textContent = "선택 없음";
      this.calcSizeBtn.classList.add("hidden");
    } else {
      const dirCount = selected.filter((it) => it.is_dir).length;
      const fileCount = selected.length - dirCount;
      const fileBytes = selected.reduce((sum, it) => sum + (it.is_dir ? 0 : it.size), 0);
      if (dirCount === 0) {
        this.selectedInfoEl.textContent = `${fileCount}개 (${formatBytes(fileBytes)})`;
        this.calcSizeBtn.classList.add("hidden");
      } else {
        this.selectedInfoEl.textContent =
          fileCount === 0
            ? `폴더 ${dirCount}개 · 용량 미계산`
            : `폴더 ${dirCount}개 + 파일 ${fileCount}개 (${formatBytes(fileBytes)}+ · 폴더 미계산)`;
        this.calcSizeBtn.classList.remove("hidden");
        this.calcSizeBtn.disabled = false;
        this.calcSizeBtn.textContent = "용량 계산";
      }
    }
    if (typeof scheduleAdaptiveGuardPreview === "function") {
      scheduleAdaptiveGuardPreview();
    }
  }

  async calculateSelectedSize() {
    const selected = this.getSelectedItems();
    if (!this.currentEndpoint || selected.length === 0) return;
    const myCalcToken = ++this.sizeCalcToken;
    this.calcSizeBtn.disabled = true;
    this.calcSizeBtn.textContent = "계산 중...";
    try {
      const res = await invoke("calculate_selection_size", {
        ep: this.currentEndpoint,
        items: selected,
      });
      if (myCalcToken !== this.sizeCalcToken) return;
      this.selectedInfoEl.textContent =
        `폴더 ${res.dir_count}개 · 총 ${formatBytes(res.total_bytes)} (파일 ${res.file_count}개)`;
      this.calcSizeBtn.textContent = "재계산";
    } catch (e) {
      if (myCalcToken !== this.sizeCalcToken) return;
      this.selectedInfoEl.textContent = "용량 확인 실패";
      this.calcSizeBtn.textContent = "용량 계산";
      showToast(`폴더 용량 계산 실패: ${e}`, "err");
    } finally {
      if (myCalcToken === this.sizeCalcToken) {
        this.calcSizeBtn.disabled = false;
      }
    }
  }

  async createFolderInCurrent() {
    if (!this.currentEndpoint || isTransferring) return;
    const name = await showPrompt("새 폴더 만들기", "생성할 폴더 이름을 입력해 주세요.", "");
    if (name === null || !name.trim()) return;
    try {
      await invoke("create_folder", {
        ep: this.currentEndpoint,
        parentDir: this.currentPath,
        name: name.trim(),
      });
      appendLogLine(logConsole, `📁 새 폴더 생성: ${this.currentEndpoint.label} /${this.currentPath ? `${this.currentPath}/` : ""}${name.trim()}`);
      showToast(`폴더 '${name.trim()}'을(를) 생성했습니다.`, "ok");
      await this.refreshQuiet();
    } catch (e) {
      showToast(`폴더 생성 실패: ${e}`, "err");
    }
  }

  async renameSelectedItem() {
    const selected = this.getSelectedItems();
    if (!this.currentEndpoint || selected.length !== 1 || isTransferring) return;
    const item = selected[0];
    const newName = await showPrompt(
      "이름 변경",
      `'${item.name}'의 새 이름을 입력해 주세요.`,
      item.name
    );
    if (newName === null || !newName.trim() || newName.trim() === item.name) return;
    try {
      await invoke("rename_item", {
        ep: this.currentEndpoint,
        relPath: item.rel_path,
        isDir: item.is_dir,
        newName: newName.trim(),
      });
      appendLogLine(logConsole, `✏️ 이름 변경: '${item.name}' → '${newName.trim()}'`);
      showToast(`이름을 '${newName.trim()}'(으)로 변경했습니다.`, "ok");
      await this.refresh();
    } catch (e) {
      showToast(`이름 변경 실패: ${e}`, "err");
    }
  }

  async deleteSelectedItems() {
    const selected = this.getSelectedItems();
    if (!this.currentEndpoint || selected.length === 0 || isTransferring) return;
    const preview = selected.slice(0, 6).map((it) => `• ${it.name}${it.is_dir ? " (폴더)" : ""}`).join("\n");
    const extra = selected.length > 6 ? `\n… 외 ${selected.length - 6}개` : "";
    const ok = await showConfirm(
      "항목 삭제 확인",
      `선택한 ${selected.length}개 항목을 삭제할까요?\n(로컬 캐시 비우기가 아니라 실제 클라우드 항목이 삭제됩니다.)\n\n${preview}${extra}`
    );
    if (!ok) return;
    try {
      const cnt = await invoke("delete_items", {
        ep: this.currentEndpoint,
        items: selected,
      });
      appendLogLine(logConsole, `🗑️ 항목 삭제 완료: ${this.currentEndpoint.label} (${cnt}개)`);
      showToast(`${cnt}개 항목을 삭제했습니다.`, "ok");
      await this.refresh();
    } catch (e) {
      showToast(`삭제 실패: ${e}`, "err");
    }
  }

  getSelectedItems() {
    return this.entries
      .filter((e) => this.selectedPaths.has(e.rel_path))
      .map((e) => ({
        name: e.name,
        rel_path: e.rel_path,
        is_dir: e.is_dir,
        size: e.size,
      }));
  }
}

// 앱 상태
const leftPane = new CloudPaneController("left");
const rightPane = new CloudPaneController("right");

const logConsole = document.getElementById("log-console");
const progressFill = document.getElementById("progress-fill");
const statusText = document.getElementById("status-text");
const ssdFreeText = document.getElementById("ssd-free-text");

const modeEls = {
  gdrive: document.getElementById("mode-gdrive"),
  onedrive: document.getElementById("mode-onedrive"),
  icloud: document.getElementById("mode-icloud"),
};

let isTransferring = false;
let isPreflighting = false;
let wizardBusy = false;
let wizardRemotes = new Set();
let icloudContinueState = null;
let lastTransferReport = null;
let reportFilter = "all";
let guardPreviewTimer = null;
let currentTransferStage = "idle";
let lastActiveStageBeforeEnd = "copy";

function renderAdaptiveGuardPlan(plan) {
  if (!plan) return;
  const batchEl = document.getElementById("ag-batch");
  const resEl = document.getElementById("ag-reserve");
  const speedEl = document.getElementById("ag-speed");
  const pillEl = document.getElementById("auto-guard-pill");
  if (!batchEl || !resEl) return;

  const batchGb = plan.batch_limit_bytes / GB;
  const reserveGb = plan.reserve_bytes / GB;
  const freeGb = plan.free_bytes / GB;
  const totalGb = plan.total_bytes / GB;
  const availGb = plan.avail_buffer_bytes / GB;
  const speedMb = plan.speed_bps / (1024 * 1024);

  batchEl.textContent = plan.batch_limit_bytes > 0 ? `${batchGb.toFixed(batchGb < 1 ? 2 : 1)} GB` : "부족";
  resEl.textContent = `${reserveGb.toFixed(1)} GB`;

  if (plan.speed_measured) {
    speedEl.textContent = `${speedMb.toFixed(1)} MB/s`;
    speedEl.classList.remove("hidden");
  } else {
    speedEl.classList.add("hidden");
  }

  const speedNote = plan.speed_measured
    ? `실측 속도(EWMA): ${speedMb.toFixed(1)} MB/s`
    : `초기 탐색 기준: ${speedMb.toFixed(0)} MB/s (전송 시작 후 실측 자동 보정)`;
  pillEl.title =
    `적응형 Disk Guard 자동 산출\n` +
    `• Mac SSD: 여유 ${freeGb.toFixed(1)} GB / 전체 ${totalGb.toFixed(0)} GB\n` +
    `• 동적 최소 여유선: ${reserveGb.toFixed(1)} GB (실효 버퍼 ${availGb.toFixed(1)} GB, ×${plan.disk_multiplier})\n` +
    `• ${speedNote}\n` +
    `• 최적 배치 한도: ${batchGb.toFixed(2)} GB (최대 ${plan.max_files_per_batch}개 파일/배치)`;
}

async function refreshAdaptiveGuardPreview() {
  if (isTransferring) return;
  try {
    const lSel = leftPane.getSelectedItems();
    const rSel = rightPane.getSelectedItems();
    const chosen = lSel.length > 0 ? lSel : rSel;
    const remainingBytes = chosen.reduce((sum, it) => sum + (it.is_dir ? 0 : it.size), 0);
    const remainingFiles = chosen.length;
    const bothBridge = Boolean(
      leftPane.currentEndpoint &&
        rightPane.currentEndpoint &&
        leftPane.currentEndpoint.is_local_bridge &&
        rightPane.currentEndpoint.is_local_bridge
    );
    const plan = await invoke("get_adaptive_guard_preview", {
      remainingBytes,
      remainingFiles,
      diskMultiplier: bothBridge ? 2 : 1,
    });
    renderAdaptiveGuardPlan(plan);
  } catch (_) {
    // 무시
  }
}

function scheduleAdaptiveGuardPreview() {
  if (guardPreviewTimer) clearTimeout(guardPreviewTimer);
  guardPreviewTimer = setTimeout(() => {
    guardPreviewTimer = null;
    refreshAdaptiveGuardPreview();
  }, 80);
}

const STAGE_ORDER = ["copy", "verify", "sync_gate", "commit"];

function updateStageStepper(stage, skippedStages = []) {
  currentTransferStage = stage;
  const skippedSet = new Set(skippedStages || []);
  const chips = document.querySelectorAll("#stage-stepper .stage-chip");
  chips.forEach((c) => c.classList.remove("active", "done", "skipped", "cancelled", "failed"));

  if (stage === "idle") {
    return;
  }

  if (stage === "done") {
    chips.forEach((c) => {
      if (skippedSet.has(c.dataset.stage)) c.classList.add("skipped");
      else c.classList.add("done");
    });
    return;
  }

  if (stage === "cancelled" || stage === "failed") {
    const stopIdx = Math.max(0, STAGE_ORDER.indexOf(lastActiveStageBeforeEnd));
    chips.forEach((c) => {
      const st = c.dataset.stage;
      const idx = STAGE_ORDER.indexOf(st);
      if (skippedSet.has(st)) {
        c.classList.add("skipped");
      } else if (idx >= 0 && idx < stopIdx) {
        c.classList.add("done");
      } else if (idx === stopIdx) {
        c.classList.add(stage);
      }
    });
    return;
  }

  lastActiveStageBeforeEnd = stage;
  const activeIdx = STAGE_ORDER.indexOf(stage);
  chips.forEach((c) => {
    const st = c.dataset.stage;
    const idx = STAGE_ORDER.indexOf(st);
    if (skippedSet.has(st)) {
      c.classList.add("skipped");
    } else if (idx >= 0 && idx < activeIdx) {
      c.classList.add("done");
    } else if (idx === activeIdx) {
      c.classList.add("active");
    }
  });
}

function updateReportTrigger(report) {
  const btn = document.getElementById("btn-open-report");
  if (!report || report.total_files === 0) {
    btn.classList.add("hidden");
    return;
  }
  btn.classList.remove("hidden", "ok", "warn");
  const isVerifiedMove = report.report_kind === "verified_move";
  if (isVerifiedMove) {
    if (report.protected_count > 0) {
      btn.classList.add("warn");
      btn.textContent = `🛡️ 검증 리포트 (원본 보호 ${report.protected_count}건)`;
    } else {
      btn.classList.add("ok");
      btn.textContent = `✅ 검증 리포트 (${report.verified_count}/${report.total_files} 확인)`;
    }
  } else {
    if (report.cloud_delayed_count > 0) {
      btn.classList.add("warn");
      btn.textContent = `⏳ 전송 결과 리포트 (반영 지연 ${report.cloud_delayed_count}건)`;
    } else {
      btn.classList.add("ok");
      btn.textContent = `📋 전송 결과 리포트 (${report.total_files}건)`;
    }
  }
}

function renderReportModal(report) {
  if (!report) return;
  const isVerifiedMove = report.report_kind === "verified_move";
  const titleEl = document.getElementById("report-title");
  const subEl = document.getElementById("report-subtitle");
  const footEl = document.getElementById("report-foot-note");
  const algoEl = document.getElementById("report-algo-pill");
  const tabBtns = document.querySelectorAll("#report-filter-tabs .wiz-tab");

  if (isVerifiedMove) {
    titleEl.textContent = "무결성 검증 이동 리포트";
    subEl.textContent =
      report.protected_count > 0
        ? `총 ${report.total_files}개 중 ${report.deleted_count}개 검증·삭제 완료, ${report.protected_count}개는 안전을 위해 원본을 보존했습니다.`
        : `총 ${report.total_files}개 파일이 도착지에 안전하게 전송 및 검증되어 원본 정리가 완료되었습니다.`;
    algoEl.textContent = report.hash_algo
      ? `검증 기준: ${report.hash_algo.toUpperCase()} 해시 + 바이트 크기`
      : "검증 기준: 파일 존재 + 바이트 크기 (실용형)";
    footEl.textContent = "검증에 실패하거나 동기화가 미확정된 파일은 원본이 절대 삭제되지 않습니다.";
    if (tabBtns[1]) tabBtns[1].textContent = "✅ 검증 완료";
    if (tabBtns[2]) tabBtns[2].textContent = "🛡️ 원본 보호/주의";
  } else {
    const isPlainMove = report.report_kind === "move";
    titleEl.textContent = "전송 결과 리포트";
    subEl.textContent = isPlainMove
      ? `총 ${report.total_files}개 항목의 일반 이동 결과입니다. (해시 검증 미사용)`
      : report.cloud_delayed_count > 0
        ? `총 ${report.total_files}개 중 ${report.completed_count}개 복사 완료 (${report.cloud_delayed_count}개는 클라우드 반영 확인 지연으로 로컬 사본 유지)`
        : `총 ${report.total_files}개 항목의 복사 결과입니다. (복사 모드는 해시 비교를 수행하지 않습니다.)`;
    algoEl.textContent = isPlainMove
      ? "전송 방식: 일반 이동 (해시 검증 없음)"
      : "전송 방식: 일반 복사 (해시 검증 없음)";
    footEl.textContent =
      report.evict_kept_local_count > 0
        ? `로컬 사본 유지 ${report.evict_kept_local_count}건 — 필요 시 Finder에서 '공간 확보'를 사용해 주세요.`
        : isPlainMove
          ? "동일 드라이브 이동 또는 무결성 검증 비활성 상태로 이동했습니다."
          : "복사 모드에서는 출발지 원본을 변경하거나 삭제하지 않습니다.";
    if (tabBtns[1]) tabBtns[1].textContent = "✅ 전송 완료";
    if (tabBtns[2]) tabBtns[2].textContent = "⏳ 지연/건너뜀";
  }

  const grid = document.getElementById("report-summary-grid");
  const kpis = isVerifiedMove
    ? [
        {
          cls: "",
          label: "전체 대상 파일",
          val: `${report.total_files}개`,
          sub: formatBytes(report.total_bytes),
        },
        {
          cls: report.verified_count === report.total_files && report.total_files > 0 ? "ok" : "",
          label: "✅ 무결성 검증 통과",
          val: `${report.verified_count}개`,
          sub: `해시 ${report.hash_verified_count} · 크기 ${report.size_verified_count}`,
        },
        {
          cls: report.deleted_count > 0 ? "ok" : "",
          label: "🗑️ 원본 안전 삭제",
          val: `${report.deleted_count}개`,
          sub: "검증 통과 후 삭제",
        },
        {
          cls: report.protected_count > 0 ? "warn" : "",
          label: "🛡️ 원본 안전 보존",
          val: `${report.protected_count}개`,
          sub: report.protected_count > 0 ? "검증·동기화 미확정 보호됨" : "누락·실패 없음",
        },
      ]
    : [
        {
          cls: "",
          label: "전체 대상 파일",
          val: `${report.total_files}개`,
          sub: formatBytes(report.total_bytes),
        },
        {
          cls: report.completed_count > 0 ? "ok" : "",
          label: "✅ 전송 완료",
          val: `${report.completed_count}개`,
          sub: report.skipped_count > 0 ? `충돌 건너뜀 ${report.skipped_count}건` : "해시 검증 없음",
        },
        {
          cls: report.cloud_confirmed_count > 0 ? "ok" : "",
          label: "☁️ 클라우드 반영 확인",
          val: `${report.cloud_confirmed_count}개`,
          sub: report.cloud_confirmed_count > 0 ? "Sync Gate 확인됨" : "해당 없음 또는 대기",
        },
        {
          cls: report.cloud_delayed_count > 0 ? "warn" : "",
          label: "⏳ 반영 확인 지연",
          val: `${report.cloud_delayed_count}개`,
          sub: report.evict_kept_local_count > 0 ? `로컬 사본 유지 ${report.evict_kept_local_count}건` : "지연 없음",
        },
      ];

  const gridFrag = document.createDocumentFragment();
  kpis.forEach((k) => {
    const card = createEl("div", `report-kpi ${k.cls}`.trim());
    card.append(
      createEl("span", "kpi-label", k.label),
      createEl("strong", "kpi-value", k.val),
      createEl("span", "kpi-sub", k.sub)
    );
    gridFrag.appendChild(card);
  });
  grid.replaceChildren(gridFrag);

  const body = document.getElementById("report-table-body");
  const filtered = report.items.filter((it) => {
    if (isVerifiedMove) {
      if (reportFilter === "verified") return it.verified && it.source_action !== "protected";
      if (reportFilter === "protected") return !it.verified || it.source_action === "protected" || it.skipped;
      return true;
    } else {
      if (reportFilter === "verified") return !it.skipped && it.cloud_sync_state !== "delayed" && it.cloud_sync_state !== "unsupported";
      if (reportFilter === "protected") return it.skipped || it.cloud_sync_state === "delayed" || it.cloud_sync_state === "unsupported";
      return true;
    }
  });

  if (filtered.length === 0) {
    const empty = createEl("div", "pane-placeholder");
    empty.appendChild(createEl("span", "", "해당 조건의 항목이 없습니다."));
    body.replaceChildren(empty);
    return;
  }

  const frag = document.createDocumentFragment();
  filtered.forEach((it) => {
    const row = createEl("div", "report-row");
    const pathEl = createEl("span", "report-path", it.dst_rel);
    pathEl.title = `출발지: ${it.src_rel}\n도착지: ${it.dst_rel}\n상세: ${it.note}`;

    const sizeEl = createEl("span", "r-right", it.size >= 0 ? formatBytes(it.size) : "-");
    let methodCls = "kept";
    if (it.skipped || it.cloud_sync_state === "delayed" || it.cloud_sync_state === "unsupported") {
      methodCls = "protected";
    } else if (isVerifiedMove && !it.verified) {
      methodCls = "fail";
    }
    const methodEl = createEl("span", `r-badge ${methodCls}`, it.method);
    methodEl.title = it.note;

    const hashEl = createEl("span", "r-hash", it.hash_short ? `${it.hash_short}…` : "-");

    const srcWrap = createEl("div", "r-center");
    let srcLabel = it.skipped ? "⏭️ 건너뜀" : "복사 유지";
    let srcCls = it.skipped ? "protected" : "kept";
    if (it.source_action === "deleted") {
      srcLabel = "✅ 안전 삭제";
      srcCls = "deleted";
    } else if (it.source_action === "protected") {
      srcLabel = "🛡️ 원본 보존";
      srcCls = "protected";
    }
    const srcBadge = createEl("span", `r-badge ${srcCls}`, srcLabel);
    srcBadge.title = it.note;
    srcWrap.appendChild(srcBadge);

    row.append(pathEl, sizeEl, methodEl, hashEl, srcWrap);
    frag.appendChild(row);
  });
  body.replaceChildren(frag);
}

function openReportModal() {
  if (!lastTransferReport) return;
  renderReportModal(lastTransferReport);
  document.getElementById("report-backdrop").classList.remove("hidden");
}

function closeReportModal() {
  document.getElementById("report-backdrop").classList.add("hidden");
}

function getSelectedModes() {
  return {
    gdrive: modeEls.gdrive.value,
    onedrive: modeEls.onedrive.value,
    icloud: modeEls.icloud.value,
  };
}

function updateSafetyBadge() {
  const badge = document.getElementById("safety-badge");
  const textEl = document.getElementById("safety-badge-text");
  if (!badge || !textEl) return;
  const eps = [leftPane.currentEndpoint, rightPane.currentEndpoint].filter(Boolean);
  const hasThirdPartyBridge = eps.some(
    (ep) => ep.is_local_bridge && (ep.provider === "onedrive" || ep.provider === "gdrive")
  );
  if (hasThirdPartyBridge) {
    badge.classList.add("notice");
    textEl.textContent = "서드파티 Bridge · 자동 Evict 제한 가능";
    badge.title =
      "OneDrive/Google Drive 로컬 브리지는 macOS 정책상 자동 캐시 비우기(Evict)가 제한될 수 있습니다. 필요하면 Finder에서 '공간 확보'를 사용해 주세요.";
  } else {
    badge.classList.remove("notice");
    textEl.textContent = "Sync Gate 보호 활성";
    badge.title = "Mode B 쓰기 시 클라우드 서버 업로드 완료 확인 후 Evict·원본 삭제 수행";
  }
}

function setTransferBusy(busy) {
  isTransferring = busy;
  ["btn-l2r-copy", "btn-l2r-move", "btn-r2l-copy", "btn-r2l-move", "btn-wizard", "btn-rescan"].forEach(
    (id) => {
      document.getElementById(id).disabled = busy;
    }
  );
  Object.values(modeEls).forEach((el) => (el.disabled = busy));
  document.getElementById("btn-cancel").disabled = !busy;
  progressFill.classList.toggle("active", busy);
  leftPane.updateSelectionSummary();
  rightPane.updateSelectionSummary();
}

async function reloadAllEndpoints(preferInitial = false) {
  try {
    const endpoints = await invoke("get_endpoints", { modes: getSelectedModes() });
    await Promise.all([
      leftPane.reloadEndpoints(endpoints, preferInitial ? "gdrive" : null),
      rightPane.reloadEndpoints(endpoints, preferInitial ? "onedrive" : null),
    ]);
    await refreshAdaptiveGuardPreview();
  } catch (e) {
    showToast(`드라이브 목록 조회 오류: ${e}`, "err");
  }
}

function showTransferConfirmModal({ src, dst, items, dstDir, moveMode, preflight }) {
  return new Promise((resolve) => {
    const backdrop = document.getElementById("transfer-confirm-backdrop");
    const badgeEl = document.getElementById("tc-mode-badge");
    const titleEl = document.getElementById("tc-title");
    const routeEl = document.getElementById("tc-route");
    const previewEl = document.getElementById("tc-items-preview");
    const moveWarnEl = document.getElementById("tc-move-warn");
    const evictNoticeEl = document.getElementById("tc-evict-notice");
    const conflictBoxEl = document.getElementById("tc-conflict-box");
    const conflictTitleEl = document.getElementById("tc-conflict-title");
    const conflictListEl = document.getElementById("tc-conflict-list");
    const confirmBtn = document.getElementById("tc-confirm");
    const cancelBtn = document.getElementById("tc-cancel");
    const closeX = document.getElementById("tc-close-x");

    badgeEl.textContent = moveMode ? "이동" : "복사";
    badgeEl.classList.toggle("move", moveMode);
    titleEl.textContent = moveMode ? "이동 시작 전 확인" : "복사 시작 전 확인";
    confirmBtn.textContent = moveMode ? "이동 시작" : "복사 시작";

    const dstPathDisp = dstDir ? `/${dstDir}` : "/ (루트)";
    routeEl.textContent = `${src.label}  →  ${dst.label}  ${dstPathDisp}`;

    const sampleNames = items.slice(0, 4).map((it) => it.name).join(", ");
    const extra = items.length > 4 ? ` 외 ${items.length - 4}개` : "";
    previewEl.textContent = `선택 항목 ${items.length}개: ${sampleNames}${extra}`;

    moveWarnEl.classList.toggle("hidden", !moveMode);
    evictNoticeEl.classList.toggle("hidden", !(preflight && preflight.third_party_evict_notice));

    const conflicts = (preflight && preflight.conflicts) || [];
    const skipRadio = backdrop.querySelector('input[name="tc-policy"][value="skip"]');
    if (skipRadio) skipRadio.checked = true;

    if (conflicts.length > 0) {
      conflictBoxEl.classList.remove("hidden");
      conflictTitleEl.textContent = `⚠️ 도착지에 같은 이름의 항목 ${conflicts.length}개가 이미 있습니다`;
      const frag = document.createDocumentFragment();
      conflicts.forEach((name) => frag.appendChild(createEl("div", "", `• ${name}`)));
      conflictListEl.replaceChildren(frag);
    } else {
      conflictBoxEl.classList.add("hidden");
      conflictListEl.replaceChildren();
    }

    backdrop.classList.remove("hidden");

    const cleanup = (confirmed) => {
      backdrop.classList.add("hidden");
      confirmBtn.removeEventListener("click", onConfirm);
      cancelBtn.removeEventListener("click", onCancel);
      closeX.removeEventListener("click", onCancel);
      document.removeEventListener("keydown", onKey);
      const selectedRadio = backdrop.querySelector('input[name="tc-policy"]:checked');
      const conflictPolicy = selectedRadio ? selectedRadio.value : "skip";
      resolve({ confirmed, conflictPolicy });
    };
    const onConfirm = () => cleanup(true);
    const onCancel = () => cleanup(false);
    const onKey = (ev) => {
      if (ev.key === "Escape") onCancel();
    };

    confirmBtn.addEventListener("click", onConfirm);
    cancelBtn.addEventListener("click", onCancel);
    closeX.addEventListener("click", onCancel);
    document.addEventListener("keydown", onKey);
  });
}

async function startTransfer(srcPane, dstPane, moveMode) {
  if (isTransferring || isPreflighting) return;
  const items = srcPane.getSelectedItems();
  if (items.length === 0) {
    showToast("전송할 파일 또는 폴더를 먼저 선택해 주세요.", "warn");
    return;
  }
  if (!srcPane.currentEndpoint || !dstPane.currentEndpoint) return;

  const fixKorean = document.getElementById("chk-fix-korean").checked;
  let preflight = { conflicts: [], third_party_evict_notice: false, total_items: items.length, has_dirs: false };
  isPreflighting = true;
  try {
    preflight = await invoke("check_transfer_conflicts", {
      src: srcPane.currentEndpoint,
      dst: dstPane.currentEndpoint,
      items,
      dstDir: dstPane.currentPath,
      fixKoreanFilenames: fixKorean,
    });
  } catch (e) {
    showToast(String(e), "err");
    return;
  } finally {
    isPreflighting = false;
  }

  const { confirmed, conflictPolicy } = await showTransferConfirmModal({
    src: srcPane.currentEndpoint,
    dst: dstPane.currentEndpoint,
    items,
    dstDir: dstPane.currentPath,
    moveMode,
    preflight,
  });
  if (!confirmed) return;

  const guard = {
    reserve_gb: 0.0,
    batch_gb: 0.0,
    force_evict_after_read: document.getElementById("chk-force-evict").checked,
    auto_fallback_mode_a: document.getElementById("chk-fallback").checked,
    fix_korean_filenames: fixKorean,
    verify_before_delete: document.getElementById("chk-verify-move").checked,
    auto_tune: true,
  };

  // 새 전송 시작 시 이전 리포트 버튼을 숨겨 현재 작업 결과로 오해하지 않게 함
  lastTransferReport = null;
  document.getElementById("btn-open-report").classList.add("hidden");

  setTransferBusy(true);
  const initialSkipped = [];
  if (!moveMode || !guard.verify_before_delete) {
    initialSkipped.push("verify", "commit");
  }
  if (!dstPane.currentEndpoint.is_local_bridge) {
    initialSkipped.push("sync_gate");
  }
  updateStageStepper("copy", initialSkipped);
  progressFill.style.width = "4%";
  statusText.textContent = "전송 준비 중...";

  try {
    await invoke("start_transfer", {
      req: {
        src: srcPane.currentEndpoint,
        dst: dstPane.currentEndpoint,
        items,
        dst_dir: dstPane.currentPath,
        move_mode: moveMode,
        guard,
        conflict_policy: conflictPolicy,
      },
    });
  } catch (e) {
    setTransferBusy(false);
    updateStageStepper("idle");
    progressFill.style.width = "0%";
    statusText.textContent = "대기 중";
    showToast(String(e), "err");
  }
}

async function cancelTransfer() {
  const cancelBtn = document.getElementById("btn-cancel");
  cancelBtn.disabled = true;
  statusText.textContent = "전송 취소 요청 중...";
  await invoke("cancel_transfer");
}

// ============================================================
// 클라우드 연결 마법사 (Setup Wizard)
// ============================================================
const wizardBackdrop = document.getElementById("wizard-backdrop");
const wizLog = document.getElementById("wiz-log");

function setWizardBusy(busy) {
  wizardBusy = busy;
  [
    "wiz-btn-gdrive",
    "wiz-btn-onedrive",
    "wiz-btn-ic-api",
    "wiz-btn-test",
    "wiz-btn-write-test",
    "wiz-refresh",
  ].forEach((id) => {
    const el = document.getElementById(id);
    if (el) el.disabled = busy;
  });
  document.getElementById("wiz-btn-cancel").disabled = !busy;
}

async function refreshWizardDashboard() {
  try {
    const st = await invoke("wizard_get_status");
    wizardRemotes = new Set(st.remotes);

    // S-04: 마법사 대시보드/경로 문구도 innerHTML 대신 안전한 DOM 노드로 구성
    const cfgPathEl = document.getElementById("wizard-cfg-path");
    cfgPathEl.replaceChildren(
      document.createTextNode("Rclone 설정 파일: "),
      createEl("code", "", st.config_path)
    );

    const providers = [
      { title: "Google Drive", prov: "gdrive", remote: "gdrive", list: st.bridges.gdrive || [] },
      { title: "OneDrive", prov: "onedrive", remote: "onedrive", list: st.bridges.onedrive || [] },
      { title: "iCloud Drive", prov: "icloud", remote: "iclouddrive", list: st.bridges.icloud || [] },
    ];

    const dash = document.getElementById("wiz-dashboard");
    const dashFrag = document.createDocumentFragment();
    providers.forEach((p) => {
      const hasApi = wizardRemotes.has(p.remote);
      const hasBridge = p.list.length > 0;
      const bridgeNames = p.list.map((b) => b.name).join(", ");
      let autoLabel = "연결 필요";
      let autoNone = false;
      if (p.prov === "icloud") {
        if (hasBridge) autoLabel = "Mode B";
        else if (hasApi) autoLabel = "Mode A";
        else autoNone = true;
      } else {
        if (hasApi) autoLabel = "Mode A";
        else if (hasBridge) autoLabel = "Mode B";
        else autoNone = true;
      }

      const card = createEl("div", "dash-card");
      const top = createEl("div", "dash-top");
      top.append(
        createEl("span", "dash-name", p.title),
        createEl("span", `dash-auto ${autoNone ? "none" : ""}`, autoLabel)
      );

      const lineA = createEl("div", "dash-line");
      lineA.append(
        createEl("span", "", "Mode A (API)"),
        createEl("span", `dash-badge ${hasApi ? "ok" : "warn"}`, hasApi ? `✅ ${p.remote}:` : "⚠️ 미연결")
      );

      const lineB = createEl("div", "dash-line");
      const shortBridgeText = hasBridge
        ? p.list.length > 1
          ? `✅ ${p.list.length}개 연결 (Bridge)`
          : "✅ 연결됨 (Bridge)"
        : "⚠️ 미감지";
      const badgeB = createEl(
        "span",
        `dash-badge ${hasBridge ? "ok" : "warn"}`,
        shortBridgeText
      );
      badgeB.title = bridgeNames || "로컬 브리지 미감지";
      lineB.append(createEl("span", "", "Mode B (Bridge)"), badgeB);

      card.append(top, lineA, lineB);
      dashFrag.appendChild(card);
    });
    dash.replaceChildren(dashFrag);

    // 각 탭 상태 문구 갱신
    const gdList = st.bridges.gdrive || [];
    const gdEl = document.getElementById("wiz-gd-bridge-info");
    if (gdList.length > 0) {
      gdEl.replaceChildren(
        document.createTextNode("✅ Google Drive 로컬 브리지 감지됨: "),
        createEl("strong", "", gdList.map((b) => b.name).join(", "))
      );
    } else {
      gdEl.replaceChildren(
        document.createTextNode("ℹ️ "),
        createEl("code", "", "~/Library/CloudStorage/GoogleDrive-*"),
        document.createTextNode(" 경로가 감지되지 않았습니다. (Mode A API를 사용 중이라면 설치하지 않아도 됩니다.)")
      );
    }

    const odList = st.bridges.onedrive || [];
    const odEl = document.getElementById("wiz-od-bridge-info");
    if (odList.length > 0) {
      const nodes = [document.createTextNode("✅ OneDrive 로컬 브리지 감지됨:")];
      odList.forEach((b) => {
        nodes.push(
          document.createElement("br"),
          document.createTextNode("• "),
          createEl("strong", "", b.name),
          document.createTextNode(" ("),
          createEl("code", "", b.root),
          document.createTextNode(")")
        );
      });
      odEl.replaceChildren(...nodes);
    } else {
      odEl.replaceChildren(
        document.createTextNode("⚠️ "),
        createEl("code", "", "~/Library/CloudStorage/OneDrive-*"),
        document.createTextNode(" 경로가 감지되지 않았습니다."),
        document.createElement("br"),
        document.createTextNode("OneDrive for Mac을 설치·로그인한 뒤 "),
        createEl("strong", "", "[🔄 다시 탐색]"),
        document.createTextNode("을 눌러주세요.")
      );
    }

    const icList = st.bridges.icloud || [];
    const icEl = document.getElementById("wiz-ic-bridge-info");
    if (icList.length > 0) {
      icEl.replaceChildren(
        document.createTextNode("✅ iCloud Drive 로컬 브리지 감지됨: "),
        createEl("code", "", icList[0].root)
      );
    } else {
      icEl.replaceChildren(
        document.createTextNode("⚠️ "),
        createEl("code", "", "~/Library/Mobile Documents/com~apple~CloudDocs"),
        document.createTextNode(" 경로를 찾을 수 없습니다. 시스템 설정에서 iCloud Drive를 켜 주세요.")
      );
    }
  } catch (e) {
    appendLogLine(wizLog, `⚠️ 대시보드 갱신 실패: ${e}`);
  }
}

async function openWizard() {
  wizardBackdrop.classList.remove("hidden");
  await refreshWizardDashboard();
}

async function closeWizard() {
  if (wizardBusy) {
    await invoke("wizard_cancel");
    setWizardBusy(false);
  }
  wizardBackdrop.classList.add("hidden");
  await reloadAllEndpoints(false);
}

async function connectGdrive() {
  if (wizardRemotes.has("gdrive")) {
    const ok = await showConfirm(
      "기존 연결 덮어쓰기",
      "이미 'gdrive:' (Google Drive) 리모트가 등록되어 있습니다.\n새 로그인으로 기존 설정을 덮어쓸까요?"
    );
    if (!ok) return;
  }
  const clientId = document.getElementById("wiz-gd-cid").value.trim();
  const clientSecret = document.getElementById("wiz-gd-csec").value.trim();
  if (Boolean(clientId) !== Boolean(clientSecret)) {
    showToast("개인 Client ID와 Client Secret은 둘 다 입력하거나 둘 다 비워 주세요.", "warn");
    return;
  }
  setWizardBusy(true);
  try {
    await invoke("wizard_connect_gdrive", {
      clientId: clientId || null,
      clientSecret: clientSecret || null,
    });
  } catch (e) {
    setWizardBusy(false);
    showToast(String(e), "err");
  }
}

async function connectOnedrive() {
  if (wizardRemotes.has("onedrive")) {
    const ok = await showConfirm(
      "기존 연결 덮어쓰기",
      "이미 'onedrive:' 리모트가 등록되어 있습니다.\n새 로그인으로 기존 설정을 덮어쓸까요?"
    );
    if (!ok) return;
  }
  setWizardBusy(true);
  try {
    await invoke("wizard_connect_onedrive");
  } catch (e) {
    setWizardBusy(false);
    showToast(String(e), "err");
  }
}

async function startICloudApi() {
  const appleId = document.getElementById("wiz-ic-id").value.trim();
  const password = document.getElementById("wiz-ic-pw").value;
  if (!appleId || !password) {
    showToast("Apple ID와 비밀번호를 모두 입력해 주세요.", "warn");
    return;
  }
  if (wizardRemotes.has("iclouddrive")) {
    const ok = await showConfirm(
      "기존 연결 덮어쓰기",
      "이미 'iclouddrive:' 리모트가 등록되어 있습니다.\n기존 설정을 덮어쓸까요?"
    );
    if (!ok) return;
  }

  setWizardBusy(true);
  try {
    const res = await invoke("wizard_icloud_step", {
      appleId,
      password,
      continueState: null,
      continueResult: null,
    });
    handleICloudStepResponse(res);
  } catch (e) {
    setWizardBusy(false);
    appendLogLine(wizLog, `❌ ${e}`);
    showToast(String(e), "err");
  }
}

async function submitICloud2FA() {
  if (!icloudContinueState) return;
  const code = document.getElementById("wiz-ic-2fa-input").value.trim();
  setWizardBusy(true);
  try {
    const res = await invoke("wizard_icloud_step", {
      appleId: null,
      password: null,
      continueState: icloudContinueState,
      continueResult: code,
    });
    handleICloudStepResponse(res);
  } catch (e) {
    setWizardBusy(false);
    appendLogLine(wizLog, `❌ ${e}`);
    showToast(String(e), "err");
  }
}

function handleICloudStepResponse(res) {
  setWizardBusy(false);
  if (res.done) {
    icloudContinueState = null;
    document.getElementById("wiz-ic-2fa-box").classList.add("hidden");
    document.getElementById("wiz-ic-pw").value = "";
    document.getElementById("wiz-ic-2fa-input").value = "";
    appendLogLine(wizLog, res.message);
    showToast(res.message, "ok");
    refreshWizardDashboard();
  } else {
    icloudContinueState = res.state;
    const box = document.getElementById("wiz-ic-2fa-box");
    const help = document.getElementById("wiz-ic-2fa-help");
    const input = document.getElementById("wiz-ic-2fa-input");
    help.textContent = res.error ? `${res.error} — ${res.help_text}` : res.help_text;
    input.type = res.is_password ? "password" : "text";
    input.value = "";
    box.classList.remove("hidden");
    input.focus();
  }
}

async function runWizardTestAll() {
  setWizardBusy(true);
  try {
    await invoke("wizard_test_all");
  } catch (e) {
    setWizardBusy(false);
    showToast(String(e), "err");
  }
}

async function runWizardWriteTest() {
  setWizardBusy(true);
  try {
    await invoke("wizard_test_write");
  } catch (e) {
    setWizardBusy(false);
    showToast(String(e), "err");
  }
}

// ============================================================
// 이벤트 바인딩 & Tauri 이벤트 리스너
// ============================================================
function bindEvents() {
  Object.values(modeEls).forEach((el) => {
    el.addEventListener("change", () => reloadAllEndpoints(false));
  });

  document.getElementById("btn-rescan").addEventListener("click", () => reloadAllEndpoints(false));
  document.getElementById("btn-wizard").addEventListener("click", openWizard);

  document.getElementById("btn-l2r-copy").addEventListener("click", () => startTransfer(leftPane, rightPane, false));
  document.getElementById("btn-l2r-move").addEventListener("click", () => startTransfer(leftPane, rightPane, true));
  document.getElementById("btn-r2l-copy").addEventListener("click", () => startTransfer(rightPane, leftPane, false));
  document.getElementById("btn-r2l-move").addEventListener("click", () => startTransfer(rightPane, leftPane, true));
  document.getElementById("btn-cancel").addEventListener("click", cancelTransfer);
  document.getElementById("btn-copy-log").addEventListener("click", async () => {
    const text = Array.from(logConsole.querySelectorAll(".log-line"))
      .map((el) => el.textContent || "")
      .join("\n");
    if (!text.trim()) {
      showToast("복사할 로그가 없습니다.", "info");
      return;
    }
    try {
      await navigator.clipboard.writeText(text);
      showToast("전체 로그를 클립보드에 복사했습니다.", "ok");
    } catch (_) {
      showToast("클립보드 복사에 실패했습니다.", "err");
    }
  });
  document.getElementById("btn-clear-log").addEventListener("click", () => (logConsole.innerHTML = ""));

  // 추가 옵션 팝오버 토글 및 외부 클릭 시 닫기
  const moreBtn = document.getElementById("btn-more-options");
  const morePop = document.getElementById("more-options-popover");
  moreBtn.addEventListener("click", (ev) => {
    ev.stopPropagation();
    const isHidden = morePop.classList.toggle("hidden");
    moreBtn.setAttribute("aria-expanded", String(!isHidden));
  });
  morePop.addEventListener("click", (ev) => ev.stopPropagation());
  document.addEventListener("click", () => {
    if (!morePop.classList.contains("hidden")) {
      morePop.classList.add("hidden");
      moreBtn.setAttribute("aria-expanded", "false");
    }
  });

  document.getElementById("chk-show-hidden").addEventListener("change", () => {
    leftPane.refreshQuiet();
    rightPane.refreshQuiet();
  });

  // 항목 6: 창이 다시 앞으로 올 때 현재 폴더 조용히 새로고침 (마법사 OAuth 재기동 중에는 경쟁 방지)
  let focusRefreshTimer = null;
  window.addEventListener("focus", () => {
    if (!wizardBackdrop.classList.contains("hidden")) return;
    if (focusRefreshTimer) clearTimeout(focusRefreshTimer);
    focusRefreshTimer = setTimeout(() => {
      focusRefreshTimer = null;
      leftPane.refreshQuiet();
      rightPane.refreshQuiet();
    }, 350);
  });
  document.getElementById("btn-open-report").addEventListener("click", openReportModal);
  document.getElementById("report-close-x").addEventListener("click", closeReportModal);
  document.getElementById("report-close-btn").addEventListener("click", closeReportModal);
  document.querySelectorAll("#report-filter-tabs .wiz-tab").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll("#report-filter-tabs .wiz-tab").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active");
      reportFilter = btn.dataset.rfilter || "all";
      renderReportModal(lastTransferReport);
    });
  });

  // 마법사 탭 전환 (#wizard-backdrop 범위로 한정해 리포트 필터 탭과 충돌 방지)
  document.querySelectorAll("#wizard-backdrop .wiz-tab").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll("#wizard-backdrop .wiz-tab").forEach((b) => b.classList.remove("active"));
      document.querySelectorAll("#wizard-backdrop .wiz-panel").forEach((p) => p.classList.remove("active"));
      btn.classList.add("active");
      document.getElementById(`wiz-panel-${btn.dataset.tab}`).classList.add("active");
    });
  });

  document.getElementById("wiz-refresh").addEventListener("click", refreshWizardDashboard);
  document.getElementById("wiz-close-x").addEventListener("click", closeWizard);
  document.getElementById("wiz-btn-close").addEventListener("click", closeWizard);
  document.getElementById("wiz-btn-gdrive").addEventListener("click", connectGdrive);
  document.getElementById("wiz-btn-gd-guide").addEventListener("click", () =>
    invoke("open_external_url", { url: "https://rclone.org/drive/#making-your-own-client-id" })
  );
  document.getElementById("wiz-btn-onedrive").addEventListener("click", connectOnedrive);
  document.getElementById("wiz-btn-od-rescan").addEventListener("click", refreshWizardDashboard);
  document.getElementById("wiz-btn-od-finder").addEventListener("click", async () => {
    const st = await invoke("wizard_get_status");
    const first = (st.bridges.onedrive || [])[0];
    if (first) {
      await invoke("open_in_finder", { path: first.root });
    } else {
      showToast("OneDrive 로컬 브리지 폴더가 아직 없습니다. OneDrive 앱 로그인 후 다시 탐색해 주세요.", "warn");
    }
  });
  document.getElementById("wiz-btn-od-dl").addEventListener("click", () =>
    invoke("open_external_url", { url: "https://www.microsoft.com/microsoft-365/onedrive/download" })
  );
  document.getElementById("wiz-btn-ic-settings").addEventListener("click", () =>
    invoke("open_icloud_settings")
  );
  document.getElementById("wiz-btn-ic-finder").addEventListener("click", async () => {
    const st = await invoke("wizard_get_status");
    const first = (st.bridges.icloud || [])[0];
    if (first) {
      await invoke("open_in_finder", { path: first.root });
    } else {
      showToast("iCloud Drive 폴더가 아직 활성화되지 않았습니다.", "warn");
    }
  });
  document.getElementById("wiz-btn-ic-rescan").addEventListener("click", refreshWizardDashboard);
  document.getElementById("wiz-btn-ic-api").addEventListener("click", startICloudApi);
  document.getElementById("wiz-btn-ic-2fa-submit").addEventListener("click", submitICloud2FA);
  document.getElementById("wiz-btn-ic-2fa-cancel").addEventListener("click", () => {
    icloudContinueState = null;
    document.getElementById("wiz-ic-2fa-box").classList.add("hidden");
  });
  document.getElementById("wiz-btn-test").addEventListener("click", runWizardTestAll);
  document.getElementById("wiz-btn-write-test").addEventListener("click", runWizardWriteTest);
  document.getElementById("wiz-btn-cancel").addEventListener("click", async () => {
    appendLogLine(wizLog, "⏹ 작업 취소를 요청했습니다...");
    await invoke("wizard_cancel");
  });
}

async function setupListeners() {
  await listen("transfer-log", (ev) => {
    appendLogLine(logConsole, String(ev.payload));
  });

  await listen("transfer-progress", (ev) => {
    const { done, total, percent, message } = ev.payload;
    const pct =
      typeof percent === "number"
        ? Math.max(0, Math.min(99, Math.round(percent)))
        : total > 0
          ? Math.min(99, Math.round((done / total) * 100))
          : 0;
    progressFill.style.width = `${pct}%`;
    statusText.textContent = message;
  });

  await listen("transfer-stage", (ev) => {
    const { stage, skipped_stages } = ev.payload || {};
    if (stage) updateStageStepper(stage, skipped_stages || []);
  });

  await listen("transfer-dst-updated", (ev) => {
    const { dst_fs, dst_dir } = ev.payload || {};
    [leftPane, rightPane].forEach((pane) => {
      if (
        pane.currentEndpoint &&
        pane.currentEndpoint.fs === dst_fs &&
        pane.currentPath === (dst_dir || "")
      ) {
        pane.scheduleQuietRefresh(400);
      }
    });
  });

  await listen("disk-guard-plan", (ev) => {
    if (ev.payload) renderAdaptiveGuardPlan(ev.payload);
  });

  await listen("transfer-finished", async (ev) => {
    const { ok, cancelled, move_mode, message, report, dst_endpoint, created_dst_paths } = ev.payload;
    setTransferBusy(false);
    // 취소/오류/완료 로그는 여기서 정확히 1회만 기록 (중복 방지)
    if (cancelled) {
      appendLogLine(logConsole, `⏹ ${message}`);
    } else if (!ok) {
      appendLogLine(logConsole, `⚠️ ${message}`);
    } else {
      appendLogLine(logConsole, message);
    }

    if (ok) {
      progressFill.style.width = "100%";
      statusText.textContent = "완료";
    } else {
      statusText.textContent = cancelled ? "중단됨" : "오류로 중단됨";
    }

    if (report) {
      lastTransferReport = report;
      reportFilter = "all";
      document.querySelectorAll("#report-filter-tabs .wiz-tab").forEach((b) => {
        b.classList.toggle("active", b.dataset.rfilter === "all");
      });
      updateReportTrigger(report);
      if (report.report_kind === "verified_move" && report.total_files > 0) {
        openReportModal();
      }
    }

    const toastKind = ok && !(report && (report.protected_count > 0 || report.cloud_delayed_count > 0)) ? "ok" : "warn";
    showToast(message, toastKind);
    await Promise.all([leftPane.refreshQuiet(), rightPane.refreshQuiet()]);

    // 취소 시점에 도착지에 새로 쓰인 잔여 파일 정리 여부 확인 (이동 원본은 절대 건드리지 않음)
    if (cancelled && dst_endpoint && Array.isArray(created_dst_paths) && created_dst_paths.length > 0) {
      const names = created_dst_paths.slice(0, 5).map((c) => `• ${c.rel_path}`).join("\n");
      const more = created_dst_paths.length > 5 ? `\n… 외 ${created_dst_paths.length - 5}개` : "";
      const note = move_mode
        ? "출발지 원본 파일은 안전하게 보존되었습니다.\n취소 전 도착지에 이미 복사된 아래 파일만 지울까요?"
        : "취소 전 도착지에 이미 복사된 아래 파일을 지울까요?";
      const shouldClean = await showConfirm(
        "도착지 잔여 파일 정리",
        `${note}\n\n${names}${more}`
      );
      if (shouldClean) {
        try {
          const removed = await invoke("cleanup_cancelled_dst_files", {
            dst: dst_endpoint,
            relPaths: created_dst_paths.map((c) => c.rel_path),
          });
          appendLogLine(logConsole, `🧹 취소된 도착지 잔여 파일 ${removed}개를 정리했습니다.`);
          showToast(`도착지 잔여 파일 ${removed}개를 정리했습니다.`, "ok");
          await Promise.all([leftPane.refreshQuiet(), rightPane.refreshQuiet()]);
        } catch (e) {
          appendLogLine(logConsole, `⚠️ 도착지 잔여 파일 정리 실패: ${e}`);
          showToast(`잔여 파일 정리 실패: ${e}`, "err");
        }
      }
    }
  });

  await listen("live-stats", (ev) => {
    const { free_bytes, transferring, speed, current_name, percentage } = ev.payload;
    if (free_bytes > 0) {
      ssdFreeText.textContent = `${(free_bytes / GB).toFixed(1)} GB`;
      if (!transferring) scheduleAdaptiveGuardPreview();
    }
    // Sync Gate / 무결성 검증 구간 문구를 덮어쓰지 않도록 복사(copy) 단계에서만 실시간 속도 표시
    if (transferring && current_name && currentTransferStage === "copy") {
      statusText.textContent = `${current_name} (${percentage}%) · ${formatBytes(speed)}/s`;
    }
  });

  await listen("wizard-log", (ev) => {
    appendLogLine(wizLog, String(ev.payload));
  });

  await listen("wizard-finished", async (ev) => {
    const { ok, message } = ev.payload;
    setWizardBusy(false);
    appendLogLine(wizLog, message);
    showToast(message, ok ? "ok" : "warn");
    await refreshWizardDashboard();
  });
}

async function bootstrap() {
  document.getElementById("chk-force-evict").checked = false;
  bindEvents();
  await setupListeners();

  try {
    const init = await invoke("get_initial_state");
    if (init.free_bytes > 0) {
      ssdFreeText.textContent = `${(init.free_bytes / GB).toFixed(1)} GB`;
    }
    await reloadAllEndpoints(true);
    if (init.open_setup_on_start) {
      await openWizard();
    }
  } catch (e) {
    showToast(`초기화 오류: ${e}`, "err");
  }
}

bootstrap();
