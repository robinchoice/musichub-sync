<script>
  import { invoke } from '@tauri-apps/api/core';
  import { enable } from '@tauri-apps/plugin-autostart';
  import { open } from '@tauri-apps/plugin-dialog';

  let { info } = $props();
  const t = (de, en) => navigator.language.startsWith('de') ? de : en;
  let choices = $state(null);
  let selected = $state(null);
  let confirm = $state(null);
  let busy = $state(false);
  let message = $state('');
  let edits = $state({});

  function review(song, pending) {
    return run(async () => {
      const choices = pending.map((c) => {
        const key = JSON.stringify([c.trackId, c.path, c.hash]);
        return { ...c, kind: key in edits ? edits[key] || null : c.kind };
      });
      await invoke('review_song', { song, choices });
      edits = {};
    });
  }

  async function run(task) {
    if (busy) return;
    busy = true;
    message = '';
    try {
      await task();
    } catch (error) {
      message = String(error);
    } finally {
      busy = false;
    }
  }

  function choose() {
    return run(async () => {
      selected = null;
      choices = await invoke('projects');
    });
  }

  function bind() {
    return run(async () => {
      const folder = await open({ directory: true });
      if (!folder) return;
      const setup = info.status.state === 'setup';
      await invoke('bind_song', { song: { ...selected, folder } });
      if (setup) await enable().catch(() => {});
      choices = null;
    });
  }

  function share(song) {
    return run(async () => {
      confirm = null;
      const name = await invoke('share_song', { song });
      message = t('Geteilt · ', 'Shared · ') + name;
    });
  }
</script>

<section>
  <b>{t('Songordner', 'Song folders')}</b>
  {#each info.songs ?? [] as song (song.trackId)}
    {@const pending = info.status.pending.filter((c) => c.trackId === song.trackId)}
    {@const project = info.status.projects.find((p) => p.id === song.projectId)}
    {@const title = project?.choices.find(([id]) => id === song.trackId)?.[1]}
    <div>
      <b>{project?.name ?? song.projectId} · {title ?? song.trackId}</b>
      <p class="muted">{song.folder}</p>
      {#if pending.length || song.since == null}
        <p>{t('Vor dem Upload prüfen. Neue Dateien in Stems/ und Versionen/ synchronisieren danach automatisch. Direkte Exporte hier zuordnen. „Lokal“ lässt die Datei auf diesem Rechner.', 'Review before upload. New files in Stems/ and Versionen/ then sync automatically. Assign direct exports here. “Local” keeps a file on this computer.')}</p>
        {#each pending as file}
          {@const key = JSON.stringify([file.trackId, file.path, file.hash])}
          <label>{file.path}
            <select value={edits[key] ?? file.kind ?? ''} onchange={(e) => (edits[key] = e.currentTarget.value)}>
              <option value="">{t('Lokal', 'Local')}</option>
              {#if file.kind !== 'version'}<option value="stem">Stem</option>{/if}
              {#if file.kind !== 'stem'}<option value="version">Version</option>{/if}
            </select>
          </label>
        {/each}
        <button class="btn primary" disabled={busy || !info.status.reviewedTracks.includes(song.trackId) || !['attention', 'synced'].includes(info.status.state) || info.paused} onclick={() => review(song, pending)}>{t('Auswahl freigeben', 'Approve selection')}</button>
      {/if}
      <button class="btn" onclick={() => invoke('open_folder', { path: song.trackId })}>{t('Öffnen', 'Open')}</button>
      <button class="btn" disabled={busy} onclick={() => run(() => invoke('unlink_song', { trackId: song.trackId }))}>{t('Trennen', 'Unlink')}</button>
      {#if confirm === song.trackId}
        <p>{t('Logic schließen und Medien im Paket sichern. Das ZIP enthält das gesamte .logicx-Paket inklusive Aufnahmen. Externe Medien fehlen. Maximal 8 GiB als ZIP, abhängig vom freien Hub-Speicher. Temporär ist Platz für eine Kopie nötig.', 'Close Logic and consolidate media. The ZIP includes the entire .logicx package including recordings. External media are excluded. ZIP limit 8 GiB, subject to available hub storage. Allow space for a temporary copy.')}</p>
        <button class="btn primary" disabled={busy} onclick={() => share(song)}>{t('Geschlossen · ZIP teilen', 'Closed · Share ZIP')}</button>
        <button class="btn" onclick={() => (confirm = null)}>{t('Abbrechen', 'Cancel')}</button>
      {:else}
        <button class="btn" disabled={busy} onclick={() => (confirm = song.trackId)}>{t('Projektstand teilen', 'Share snapshot')}</button>
      {/if}
    </div>
  {/each}
  {#if choices}
    <p>{t('Wähle nur den Songordner. Direkte Audioexporte werden zur Prüfung angezeigt. Stems/ und Versionen/ werden bei Bedarf angelegt. Keine Löschungen. Lokal entfernte Dateien kommen zurück.', 'Choose only the song folder. Review direct audio exports. Missing Stems/ and Versionen/ folders will be created. No deletions. Locally removed files return.')}</p>
    {#if !info.songs}
      <p>{t('Mit der ersten Verknüpfung endet der Vollabgleich aller Projekte. Der alte Ordner bleibt liegen. Trennen startet ihn nicht wieder.', 'The first link stops full sync for all projects. The old folder stays. Unlinking will not restart it.')}</p>
    {/if}
    <select aria-label={t('Hub-Track', 'Hub track')} bind:value={selected}>
      <option value={null}>{t('Hub-Track auswählen', 'Select hub track')}</option>
      {#each choices as project}
        {#each project.choices as [id, name]}
          <option value={{ trackId: id, projectId: project.id }} disabled={info.songs?.some((s) => s.trackId === id)}>{project.name} · {name} · {id.slice(0, 8)}</option>
        {/each}
      {/each}
    </select>
    <button class="btn primary" disabled={!selected || busy} onclick={bind}>{t('Ordner wählen und verbinden', 'Choose folder and link')}</button>
    <button class="btn" disabled={busy} onclick={() => (choices = null)}>{t('Zurück', 'Back')}</button>
  {:else}
    <button class="btn" disabled={busy} onclick={choose}>{t('Song verknüpfen', 'Link song')}</button>
  {/if}
  <p role="status" class:muted={busy}>{busy ? t('In Arbeit …', 'Working …') : message}</p>
</section>

<style>
  section { padding: 8px 12px; background: var(--raised); border-radius: 12px; overflow-wrap: anywhere; }
  label { display: block; font-size: 13px; margin-top: 6px; }
  div { border-top: 1px solid var(--line); padding: 8px 0; margin-top: 6px; }
  p { font-size: 13px; margin: 4px 0; }
  button, select { margin: 5px 2px; }
  select { width: calc(100% - 4px); padding: 6px; background: var(--overlay); color: var(--text); }
</style>
