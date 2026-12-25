// Global app state (Svelte 5 runes). Components read fields directly and call methods.
import { listen } from "@tauri-apps/api/event";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  api,
  errorText,
  type AccountStore,
  type Appearance,
  type CoopEvent,
  type ThemePref,
  type Instance,
  type Job,
  type ManualDownload,
  type Overrides,
  type SessionView,
  type Settings,
  type VersionManifest,
} from "./api";
import { installedVersion } from "./install.svelte";

export type Route =
  | { name: "home" }
  | { name: "logs"; id: string }
  | { name: "content"; id: string }
  /** `from`: the instance whose mods page opened it. */
  | { name: "discover"; from?: string }
  | { name: "accounts" }
  | { name: "game" }
  | { name: "settings" };

export type MenuItem =
  | { label: string; icon?: string; run: () => void; danger?: boolean; disabled?: boolean }
  | "separator";

/** Mods about to be removed that others can't run without. */
export interface RemoveRequest {
  instanceId: string;
  items: { file: string; title: string }[];
  dependents: string[];
}

export interface Snack {
  id: number;
  text: string;
  action?: { label: string; run: () => void };
}

class AppState {
  ready = $state(false);
  fatal = $state<string | null>(null);
  version = $state("");
  dataDir = $state("");
  settings = $state<Settings | null>(null);
  accounts = $state<AccountStore>({ accounts: [], active: null });
  instances = $state<Instance[]>([]);
  sessions = $state<Record<string, SessionView>>({});
  selectedId = $state<string | null>(null);
  #route = $state<Route>({ name: "home" });
  #back: Route[] = [];
  #forward: Route[] = [];

  /** The page shown. Setting it records history for the mouse back and forward buttons. */
  get route(): Route {
    return this.#route;
  }
  set route(next: Route) {
    if (JSON.stringify(next) === JSON.stringify(this.#route)) return;
    this.#back.push(this.#route);
    if (this.#back.length > 50) this.#back.shift();
    this.#forward = [];
    this.#route = next;
  }

  back() {
    const prev = this.#back.pop();
    if (!prev) return;
    this.#forward.push(this.#route);
    this.#route = prev;
  }

  forward() {
    const next = this.#forward.pop();
    if (!next) return;
    this.#back.push(this.#route);
    this.#route = next;
  }
  manifest = $state<VersionManifest | null>(null);
  manifestError = $state<string | null>(null);
  snack = $state<Snack | null>(null);
  serverId = $state<string | null>(null);
  dialog = $state<{ server: string } | "new-instance" | "quit" | "msa" | "import" | "coop" | { coop: string } | { delete: string } | { duplicate: string } | { removeContent: RemoveRequest } | null>(null);
  paletteOpen = $state(false);
  sheetOpen = $state(false);
  /** The open section of Settings, kept while moving around the app. */
  settingsTab = $state<"appearance" | "play" | "java" | "services" | "storage">("appearance");
  /** Bumped whenever a live co-op change lands on a hosted instance. */
  coopEpoch = $state(0);
  lastCoopEvent = $state<CoopEvent | null>(null);
  curseforgeConfigured = $state(false);
  curseforgeBuiltin = $state(false);
  curseforgeCustomKey = $state(false);
  horizonSupported = $state(false);
  jobs = $state<Job[]>([]);
  /** Instance the Discover page installs into. */
  targetId = $state<string | null>(null);
  /** The theme editor's unsaved theme, shown live while it's open. */
  themePreview = $state<{ appearance: Appearance; theme: ThemePref } | null>(null);
  /** The open right-click menu. */
  menu = $state<{ x: number; y: number; items: MenuItem[] } | null>(null);
  /** Files waiting to be downloaded by hand, per instance. */
  manual = $state<{ instanceId: string; items: ManualDownload[] } | null>(null);
  /** Bumped when a session finishes so overview caches invalidate cleanly. */
  overviewEpoch = $state(0);
  #jobPoll: ReturnType<typeof setTimeout> | null = null;
  #jobPollSeq = 0;
  #jobHandlers = new Map<number, (job: Job) => void>();

  #poll: ReturnType<typeof setTimeout> | null = null;
  #sessionPollSeq = 0;
  #snackTimer: ReturnType<typeof setTimeout> | null = null;
  #instSaveSeq = new Map<string, number>();

  selected = $derived(this.instances.find((i) => i.id === this.selectedId) ?? this.instances[0] ?? null);
  activeAccount = $derived(this.accounts.accounts.find((a) => a.uuid === this.accounts.active) ?? null);

  async init() {
    try {
      const b = await api.bootstrap();
      this.settings = b.settings;
      this.accounts = b.accounts;
      this.instances = b.instances;
      this.dataDir = b.data_dir;
      this.version = b.version;
      this.curseforgeConfigured = b.curseforge_configured;
      this.curseforgeBuiltin = b.curseforge_builtin;
      this.curseforgeCustomKey = b.curseforge_custom_key;
      this.horizonSupported = b.horizon_supported;
      this.selectedId = b.instances[0]?.id ?? null;
      this.ready = true;
    } catch (e) {
      this.fatal = errorText(e);
      return;
    }
    await listen<string>("session-ended", () => {
      this.overviewEpoch++;
      void this.refreshInstances();
      void this.pollSessions();
    });
    await listen<CoopEvent>("coop-changed", (ev) => {
      const e = ev.payload;
      this.lastCoopEvent = e;
      this.coopEpoch++;
      this.overviewEpoch++;
      installedVersion.bump();
      if (e.actor !== "Host") {
        const verb =
          e.action === "added"
            ? "added"
            : e.action === "updated"
              ? "edited"
              : e.action === "removed"
                ? "removed"
                : e.action === "enabled"
                  ? "enabled"
                  : "disabled";
        this.toast(`${e.actor} ${verb} ${e.detail ?? e.path}`);
      }
    });
    await listen<string | null>("server-active", (ev) => {
      this.serverId = ev.payload;
      if (!ev.payload && !(typeof this.dialog === "object" && this.dialog && "server" in this.dialog)) {
        void api.serverStatus().then(s => this.toast(s.error ?? "Server stopped"));
      }
    });
    await listen<number>("server-ready", (ev) => {
      this.toast("Server ready at 127.0.0.1:" + ev.payload);
    });
    await listen<string>("server-close", (ev) => {
      this.dialog = { server: ev.payload };
      this.toast("Stop the server before quitting so Minecraft can save your world.");
    });
    void api.serverStatus().then(s => {
      this.serverId = s.phase && s.phase !== "stopped" ? s.id : null;
    }).catch(() => {});
    await listen("confirm-quit", () => (this.dialog = "quit"));
    void this.loadVersions();
    void this.pollSessions();
  }

  async loadVersions() {
    this.manifestError = null;
    try {
      this.manifest = await api.versions();
    } catch (e) {
      this.manifestError = errorText(e);
    }
  }

  async refreshInstances() {
    try {
      this.instances = await api.instances();
    } catch (e) {
      this.toast(`Couldn't read instances: ${errorText(e)}`);
    }
  }

  /** Polls session progress while anything is installing or running. */
  async pollSessions() {
    if (this.#poll) {
      clearTimeout(this.#poll);
      this.#poll = null;
    }
    const seq = ++this.#sessionPollSeq;
    try {
      const next = await api.sessions();
      if (seq !== this.#sessionPollSeq) return;
      this.sessions = next;
    } catch {
      if (seq !== this.#sessionPollSeq) return;
    }
    const vals = Object.values(this.sessions);
    const preparing = vals.some((s) => s.phase.kind === "preparing");
    const running = vals.some((s) => s.phase.kind === "running");
    // Fast updates during downloads/preparing, light cadence while playing.
    if (preparing || running) {
      this.#poll = setTimeout(() => void this.pollSessions(), preparing ? 300 : 1500);
    }
  }

  /** Tracks a background job; `onDone` runs once when it finishes. */
  watchJob(id: number, onDone?: (job: Job) => void) {
    if (onDone) this.#jobHandlers.set(id, onDone);
    void this.pollJobs();
  }

  async pollJobs() {
    if (this.#jobPoll) {
      clearTimeout(this.#jobPoll);
      this.#jobPoll = null;
    }
    const seq = ++this.#jobPollSeq;
    try {
      const next = await api.jobs();
      if (seq !== this.#jobPollSeq) return;
      this.jobs = next;
    } catch {
      if (seq !== this.#jobPollSeq) return;
      if (this.#jobHandlers.size > 0 || this.jobs.some((j) => j.state.kind === "running")) {
        this.#jobPoll = setTimeout(() => void this.pollJobs(), 800);
      }
      return;
    }
    for (const job of this.jobs) {
      if (job.state.kind === "running") continue;
      const handler = this.#jobHandlers.get(job.id);
      if (handler) {
        this.#jobHandlers.delete(job.id);
        handler(job);
      }
    }
    if (this.#jobHandlers.size > 0 || this.jobs.some((j) => j.state.kind === "running")) {
      this.#jobPoll = setTimeout(() => void this.pollJobs(), 400);
    }
  }

  mergeManual(instanceId: string, items: ManualDownload[]) {
    if (!items.length) return;
    if (this.manual && this.manual.instanceId === instanceId) {
      const seen = new Set(this.manual.items.map((x) => x.entry.file));
      this.manual = {
        instanceId,
        items: [...this.manual.items, ...items.filter((x) => !seen.has(x.entry.file))],
      };
    } else {
      this.manual = { instanceId, items };
    }
  }

  async openPendingManual(instanceId: string) {
    try {
      const items = await api.manualList(instanceId);
      if (!items.length) {
        await this.refreshInstances();
        this.toast("All missing files are already installed");
        return;
      }
      this.manual = { instanceId, items };
    } catch (e) {
      this.toast(errorText(e));
    }
  }

  async dismissJob(id: number) {
    await api.jobDismiss(id);
    this.jobs = this.jobs.filter((j) => j.id !== id);
  }

  toast(text: string, action?: Snack["action"]) {
    if (this.#snackTimer) clearTimeout(this.#snackTimer);
    this.snack = { id: Date.now(), text, action };
    this.#snackTimer = setTimeout(() => (this.snack = null), action ? 8000 : 4000);
  }

  /** Says why a job failed, with a way to see the details unless the player cancelled it. */
  jobFailed(message: string) {
    this.toast(message, message === "Cancelled" ? undefined : { label: "Show error log", run: () => this.showErrorLog() });
  }

  showErrorLog() {
    void api.showErrorLog().catch((e) => this.toast(errorText(e)));
  }

  select(id: string) {
    this.selectedId = id;
  }

  /** A click on an instance: select it and open its mods and packs (Horizon has none). */
  /** First click selects an instance; clicking the selected one opens its mods. */
  open(i: Instance) {
    if (this.selectedId !== i.id) this.selectedId = i.id;
    else if (i.loader !== "horizon") this.route = { name: "content", id: i.id };
  }

  /** Opens a right-click menu at the pointer (or under the focused element). */
  openMenu(e: MouseEvent | KeyboardEvent, items: MenuItem[]) {
    e.preventDefault();
    e.stopPropagation();
    if (e instanceof MouseEvent && e.clientX + e.clientY > 0) {
      this.menu = { x: e.clientX, y: e.clientY, items };
    } else {
      const r = (e.currentTarget as HTMLElement).getBoundingClientRect();
      this.menu = { x: r.left + 12, y: r.bottom - 8, items };
    }
  }

  /** Menu for an instance, wherever it's shown. */
  instanceMenu(i: Instance): MenuItem[] {
    const running = isActive(this.sessions[i.id]);
    return [
      running
        ? { label: "Stop", icon: "stop", run: () => void this.stop(i.id) }
        : { label: "Play", icon: "play_arrow", run: () => void this.play(i.id) },
      { label: "Instance settings", icon: "tune", run: () => { this.select(i.id); this.sheetOpen = true; } },
      ...(i.loader === "horizon" ? [] : [
        { label: this.serverId ? "Server console" : "Launch server", icon: "dns", run: () => (this.dialog = { server: this.serverId ?? i.id }) },
        { label: "Mods and configs", icon: "extension", run: () => (this.route = { name: "content", id: i.id }) },
        { label: i.coop_host || i.coop_guest ? "Co-op session" : "Co-op building", icon: "groups", run: () => (this.dialog = { coop: i.id }) },
      ]),
      { label: "Game log", icon: "terminal", run: () => (this.route = { name: "logs", id: i.id }) },
      { label: "Open game folder", icon: "folder_open", run: () => void api.openFolder("instance", i.id).catch((e) => this.toast(errorText(e))) },
      "separator",
      { label: i.pinned ? "Unpin" : "Pin to top", icon: "keep", run: () => void this.togglePin(i) },
      { label: "Duplicate", icon: "content_copy", disabled: running, run: () => (this.dialog = { duplicate: i.id }) },
      { label: i.icon ? "Change picture" : "Choose picture", icon: "image", run: () => void this.chooseIcon(i.id) },
      ...(i.icon ? [{ label: "Use block", icon: "deployed_code", run: () => void this.clearIcon(i.id) }] : []),
      { label: "Back up worlds now", icon: "backup", disabled: running, run: () => void this.backupNow(i.id) },
      "separator",
      { label: "Delete", icon: "delete", danger: true, disabled: running, run: () => this.askDelete(i.id) },
    ];
  }

  async togglePin(i: Instance) {
    try {
      await api.setInstancePinned(i.id, !i.pinned);
      await this.refreshInstances();
      this.toast(i.pinned ? `Unpinned ${i.name}` : `Pinned ${i.name}`);
    } catch (e) {
      this.toast(errorText(e));
    }
  }

  async duplicateInstance(id: string, name: string, includeWorlds: boolean) {
    const copy = await api.duplicateInstance(id, name, includeWorlds);
    await this.refreshInstances();
    this.selectedId = copy.id;
    this.toast(`Duplicated as ${copy.name}`);
    return copy;
  }

  async changeInstanceVersion(id: string, gameVersion: string, loader: Instance["loader"], loaderVersion: string | null) {
    const updated = await api.changeInstanceVersion(id, gameVersion, loader, loaderVersion);
    this.#replace(updated);
    this.toast(`Updated ${updated.name} to ${gameVersion}`);
    return updated;
  }

  async backupNow(id: string) {
    this.toast("Backing up worlds");
    try {
      const n = await api.backupNow(id);
      this.toast(n === 0 ? "There are no worlds to back up yet" : `Backed up ${n} world${n === 1 ? "" : "s"}`);
    } catch (e) {
      this.toast(errorText(e));
    }
  }

  /** Plays `id`. Without an account the game opens in the official Minecraft Launcher. */
  async play(id: string, repair = false, quickPlayWorld: string | null = null) {
    try {
      await api.launch(id, repair, quickPlayWorld);
      void this.pollSessions();
    } catch (e) {
      this.toast(errorText(e));
    }
  }

  async stop(id: string) {
    await api.stop(id);
    void this.pollSessions();
  }

  async createInstance(name: string, version: string, material: string | null, loader: Instance["loader"] = "vanilla", loaderVersion: string | null = null) {
    const inst = await api.createInstance(name, version, material, loader, loaderVersion);
    await this.refreshInstances();
    this.selectedId = inst.id;
    this.route = { name: "home" };
    this.toast(`Created ${inst.name}`);
  }

  async updateInstance(inst: Instance, patch: { name?: string; material?: string | null; overrides?: Overrides }) {
    const seq = (this.#instSaveSeq.get(inst.id) ?? 0) + 1;
    this.#instSaveSeq.set(inst.id, seq);
    try {
      const updated = await api.updateInstance(
        inst.id,
        patch.name ?? inst.name,
        patch.material === undefined ? inst.material : patch.material,
        patch.overrides ?? inst.overrides,
      );
      if (this.#instSaveSeq.get(inst.id) === seq) this.#replace(updated);
    } catch (e) {
      this.toast(errorText(e));
    }
  }

  replaceInstance(updated: Instance) {
    this.#replace(updated);
  }

  #replace(updated: Instance) {
    this.instances = this.instances.map((i) => (i.id === updated.id ? updated : i));
  }

  /** Lets the player pick a picture for the instance. */
  async chooseIcon(id: string) {
    const path = await openDialog({
      title: "Choose a picture",
      multiple: false,
      filters: [{ name: "Images", extensions: ["png", "jpg", "jpeg", "gif", "webp"] }],
    });
    if (typeof path !== "string") return;
    try {
      this.#replace(await api.setInstanceIcon(id, path));
    } catch (e) {
      this.toast(errorText(e));
    }
  }

  async clearIcon(id: string) {
    try {
      this.#replace(await api.clearInstanceIcon(id));
    } catch (e) {
      this.toast(errorText(e));
    }
  }

  /** Delete, asking first unless the user turned the question off. */
  askDelete(id: string) {
    if (this.settings?.confirm_delete === false) void this.deleteInstance(id);
    else this.dialog = { delete: id };
  }

  async deleteInstance(id: string) {
    const name = this.instances.find((i) => i.id === id)?.name ?? "Instance";
    try {
      await api.deleteInstance(id);
      this.sheetOpen = false;
      if ("id" in this.#route && this.#route.id === id) this.#route = { name: "home" };
      this.#back = this.#back.filter((r) => !("id" in r && r.id === id));
      this.#forward = this.#forward.filter((r) => !("id" in r && r.id === id));
      if (this.manual?.instanceId === id) this.manual = null;
      if (this.targetId === id) this.targetId = null;
      await this.refreshInstances();
      if (this.selectedId === id) this.selectedId = this.instances[0]?.id ?? null;
      this.toast(`Deleted ${name}`);
    } catch (e) {
      this.toast(errorText(e));
    }
  }

  #saveSeq = 0;

  async saveSettings(next: Settings) {
    const prev = this.settings;
    this.settings = next;
    const seq = ++this.#saveSeq;
    try {
      const saved = await api.saveSettings(next);
      // Ignore responses that a newer change has already superseded.
      if (seq === this.#saveSeq) this.settings = saved;
    } catch (e) {
      if (seq === this.#saveSeq) this.settings = prev;
      this.toast(`Couldn't save settings: ${errorText(e)}`);
    }
  }
}

export function isActive(s: SessionView | undefined): boolean {
  return s?.phase.kind === "preparing" || s?.phase.kind === "running";
}

export const app = new AppState();
