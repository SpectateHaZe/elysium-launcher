// Starting installs and reacting when they finish (shared by Discover and the sheet).
import { app } from "./store.svelte";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { api, errorText, type ContentKind, type InstalledProject, type InstallReport, type PackImport, type ProjectHit, type SortOrder, type SourceFilter } from "./api";

function plural(n: number, word: string) {
  return `${n} ${word}${n === 1 ? "" : "s"}`;
}

/** Installs a project (or a specific version) into the Discover target instance. */
export async function installProject(
  hit: ProjectHit,
  versionId: string | null = null,
  world: string | null = null,
  replaceFile: string | null = null,
): Promise<boolean> {
  if (hit.kind === "modpack") {
    await installModpack(hit, versionId);
    return true;
  }
  const instanceId = app.targetId;
  if (!instanceId) {
    app.toast("Choose an instance to install into");
    return false;
  }
  try {
    const job = await api.installContent({
      instance_id: instanceId,
      source: hit.source,
      project_id: hit.id,
      version_id: versionId,
      kind: hit.kind,
      world,
      title: hit.title,
      replace_file: replaceFile,
    });
    pending.add(key(hit));
    return await new Promise<boolean>((resolve) => {
      app.watchJob(job, (j) => {
        pending.delete(key(hit));
        void app.dismissJob(j.id);
        if (j.state.kind === "failed") {
          app.jobFailed(j.state.message);
          resolve(false);
          return;
        }
        if (j.state.kind !== "done") {
          resolve(false);
          return;
        }
        const r = j.state.result as InstallReport;
        const deps = r.installed.length - 1;
        let text = `${replaceFile ? "Updated" : "Installed"} ${hit.title}${deps > 0 ? ` and ${plural(deps, "dependency")}` : ""}`;
        if (r.via_modrinth.length) text += `. ${r.via_modrinth.join(", ")} came from Modrinth`;
        app.toast(text);
        if (r.manual.length) app.mergeManual(instanceId, r.manual);
        installedVersion.bump();
        resolve(true);
      });
    });
  } catch (e) {
    app.toast(errorText(e));
    return false;
  }
}

async function installModpack(hit: ProjectHit, versionId: string | null) {
  try {
    let version = versionId;
    if (!version) {
      const versions = await api.projectVersions(hit.source, hit.id, "modpack", null);
      const best = versions.find((v) => v.release_type === "release") ?? versions[0];
      if (!best) {
        app.toast(`${hit.title} has no downloadable versions`);
        return;
      }
      version = best.id;
    }
    const job = await api.installPack(hit.source, hit.id, version, hit.title, hit.icon_url);
    pending.add(key(hit));
    app.watchJob(job, (j) => {
      pending.delete(key(hit));
      void app.dismissJob(j.id);
      if (j.state.kind === "failed") {
        app.jobFailed(j.state.message);
        return;
      }
      if (j.state.kind !== "done") return;
      void finishPackImport(j.state.result as PackImport, hit.title);
    });
  } catch (e) {
    app.toast(errorText(e));
  }
}

export async function finishPackImport(r: PackImport, title: string) {
  await app.refreshInstances();
  app.selectedId = r.instance_id;
  app.route = { name: "home" };
  app.toast(`${title} is ready to play`);
  if (r.manual.length) app.mergeManual(r.instance_id, r.manual);
}

/** Imports a .mrpack or CurseForge export zip, from a picker when no path is given. Throws if starting fails. */
export async function importPackFile(path?: string) {
  if (!path) {
    const picked = await openDialog({ title: "Import a modpack", multiple: false, filters: [{ name: "Modpacks", extensions: ["elysium", "mrpack", "zip"] }] });
    if (typeof picked !== "string") return false;
    path = picked;
  }
  const job = await api.importPackFile(path);
  app.dialog = null;
  app.watchJob(job, (j) => {
    void app.dismissJob(j.id);
    if (j.state.kind === "failed") app.jobFailed(j.state.message);
    else if (j.state.kind === "done") void finishPackImport(j.state.result as PackImport, "The pack");
  });
  return true;
}

export function key(hit: { source: string; id: string }) {
  return `${hit.source}:${hit.id}`;
}

/** Same reduction as `title_key` in the core: no case, spacing or [loader] tags. */
function titleKey(title: string) {
  const letters = (t: string) => t.toLowerCase().replace(/[^\p{L}\p{N}]/gu, "");
  return letters(title.replace(/\[[^\]]*\]|\([^)]*\)/g, "")) || letters(title);
}

/** Whether the instance has this project, even if its file came from the other site. */
export function findInstalled(have: InstalledProject[], hit: ProjectHit): InstalledProject | null {
  const title = titleKey(hit.title);
  return have.find((h) => {
    const id = h[hit.source];
    return id ? id === hit.id : h.kind === hit.kind && h.title === title;
  }) ?? null;
}

/** Adds several projects one after another, then says how it went once. */
export async function installMany(hits: ProjectHit[]) {
  let added = 0;
  for (const hit of hits) {
    if (await installProject(hit)) added++;
  }
  if (hits.length > 1) app.toast(added === hits.length ? `Added ${plural(added, "project")}` : `Added ${added} of ${hits.length}`);
}

type Removable = { file: string; title: string };

/** Removes content, asking first when other mods can't run without it. */
export async function removeContent(instanceId: string, items: Removable[]) {
  if (!items.length) return;
  const files = new Set(items.map((i) => i.file));
  const links = await api.contentCheck(instanceId).catch(() => []);
  const dependents = new Set(links.filter((l) => files.has(l.file)).flatMap((l) => l.needed_by).filter((f) => !files.has(f)));
  if (dependents.size) {
    const titles = new Map((await api.contentList(instanceId).catch(() => [])).map((i) => [i.entry.file, i.entry.title]));
    app.dialog = { removeContent: { instanceId, items, dependents: [...dependents].map((f) => titles.get(f) ?? f.replace(/^mods\//, "")) } };
    return;
  }
  await removeNow(instanceId, items);
}

export async function removeNow(instanceId: string, items: Removable[]) {
  const tokens: string[] = [];
  let error: string | null = null;
  for (const item of items) {
    try {
      tokens.push(await api.contentRemove(instanceId, item.file));
    } catch (e) {
      error = errorText(e);
    }
  }
  changed();
  if (error) app.toast(tokens.length ? `Removed ${tokens.length} of ${items.length}. ${error}` : error);
  else {
    app.toast(items.length === 1 ? `Removed ${items[0]!.title}` : `Removed ${items.length} items`, {
      label: "Undo",
      run: () => void restore(instanceId, tokens),
    });
  }
}

async function restore(instanceId: string, tokens: string[]) {
  let error: string | null = null;
  for (const t of tokens) {
    try {
      await api.contentRestore(instanceId, t);
    } catch (e) {
      error = errorText(e);
    }
  }
  changed();
  app.toast(error ?? (tokens.length === 1 ? "Put it back" : `Put back ${tokens.length} items`));
}

function changed() {
  app.overviewEpoch++;
  installedVersion.bump();
}

/** What Discover is showing, kept while you look at other pages. */
export const discover = $state({
  kind: "mod" as ContentKind,
  source: "all" as SourceFilter,
  sort: "relevance" as SortOrder,
  category: "",
  query: "",
  hideInstalled: false,
});

/** Projects with an install in progress (reactive). */
export const pending = new (class {
  items = $state<string[]>([]);
  add(k: string) {
    this.items = [...this.items, k];
  }
  delete(k: string) {
    this.items = this.items.filter((x) => x !== k);
  }
  has(k: string) {
    return this.items.includes(k);
  }
})();

/** Bumped whenever content changes, so lists reload. */
export const installedVersion = new (class {
  n = $state(0);
  bump() {
    this.n++;
  }
})();

export const KIND_LABELS: Record<ContentKind, string> = {
  mod: "Mods",
  modpack: "Modpacks",
  resourcepack: "Resource packs",
  shader: "Shaders",
  datapack: "Data packs",
};

export function compactNumber(n: number): string {
  return new Intl.NumberFormat(undefined, { notation: "compact", maximumFractionDigits: 1 }).format(n);
}
