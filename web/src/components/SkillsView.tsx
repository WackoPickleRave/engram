import React, { useCallback, useEffect, useRef, useState } from "react";
import { Badge, Button, Card, Dialog, Icon, Input, Select } from "@/andeus";
import { apiFetch } from "@/lib/api";
import type { SkillLink, SkillSummary } from "@/types/engram";

const SLUG_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/;

export function SkillsView({
  demoMode,
  onUnauthorized,
  onReloadRecommendedChange,
  onDirtyChange,
}: {
  demoMode: boolean;
  onUnauthorized: () => void;
  onReloadRecommendedChange?: (v: boolean) => void;
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const [skills, setSkills] = useState<SkillSummary[]>([]);
  const [listLoading, setListLoading] = useState(false);
  const [listError, setListError] = useState("");
  const [reloadRecommended, setReloadRecommended] = useState(false);

  // Mobile master-detail: false = show list, true = show full-screen editor
  const [mobileEditorOpen, setMobileEditorOpen] = useState(false);

  const [activePath, setActivePath] = useState<string>("MAIN.md");
  const [isMain, setIsMain] = useState(true);
  const [fileLoading, setFileLoading] = useState(false);
  const [fileError, setFileError] = useState("");
  const [content, setContent] = useState("");
  const [savedContent, setSavedContent] = useState("");
  const [fileLoaded, setFileLoaded] = useState(false);
  const [saveStatus, setSaveStatus] = useState("Сохранено");
  const [saveError, setSaveError] = useState("");
  const [saving, setSaving] = useState(false);
  const [warnings, setWarnings] = useState<string[]>([]);
  const [links, setLinks] = useState<SkillLink[]>([]);
  const [selectedLinkSlug, setSelectedLinkSlug] = useState("");

  // Modals
  const [createOpen, setCreateOpen] = useState(false);
  const [newSlug, setNewSlug] = useState("");
  const [newName, setNewName] = useState("");
  const [newDesc, setNewDesc] = useState("");
  const [createErr, setCreateErr] = useState("");
  const [createBusy, setCreateBusy] = useState(false);

  const [deleteOpen, setDeleteOpen] = useState(false);
  const [deleteErr, setDeleteErr] = useState("");
  const [deleteBusy, setDeleteBusy] = useState(false);

  const [unsavedTargetPath, setUnsavedTargetPath] = useState<string | null>(null);
  const [unsavedErr, setUnsavedErr] = useState("");

  const [reloadOpen, setReloadOpen] = useState(false);
  const [reloadPhase, setReloadPhase] = useState<"idle" | "running" | "success" | "error">("idle");
  const [reloadStatusLoading, setReloadStatusLoading] = useState(false);
  const [reloadWarnings, setReloadWarnings] = useState<string[]>([]);
  const [reloadResultText, setReloadResultText] = useState("");
  const [reloadErr, setReloadErr] = useState("");

  const textareaRef = useRef<HTMLTextAreaElement | null>(null);

  const isDirty = fileLoaded && content !== savedContent;

  useEffect(() => {
    onDirtyChange?.(isDirty);
    return () => onDirtyChange?.(false);
  }, [isDirty, onDirtyChange]);

  useEffect(() => {
    onReloadRecommendedChange?.(reloadRecommended);
  }, [reloadRecommended, onReloadRecommendedChange]);

  const loadSkillsList = useCallback(async () => {
    setListLoading(true);
    setListError("");
    const res = await apiFetch<{
      reload_recommended?: boolean;
      skills?: SkillSummary[];
      error?: string;
    }>("/api/skills", { demoMode, onUnauthorized });
    setListLoading(false);
    if (!res.ok || !res.data) {
      setListError(res.error || "Не удалось загрузить скиллы.");
      return;
    }
    const list = Array.isArray(res.data.skills) ? res.data.skills : [];
    setSkills(list);
    setReloadRecommended(Boolean(res.data.reload_recommended));
    if (list.length > 0 && !selectedLinkSlug) {
      setSelectedLinkSlug(list[0].slug);
    }
  }, [demoMode, onUnauthorized, selectedLinkSlug]);

  const loadFile = useCallback(
    async (relPath: string) => {
      setActivePath(relPath);
      setFileLoading(true);
      setFileError("");
      setSaveError("");
      setFileLoaded(false);

      const res = await apiFetch<{
        path?: string;
        content?: string;
        is_main?: boolean;
        frontmatter_warnings?: string[];
        links?: SkillLink[];
        error?: string;
      }>(`/api/skills/file?path=${encodeURIComponent(relPath)}`, {
        demoMode,
        onUnauthorized,
      });

      setFileLoading(false);
      if (!res.ok || !res.data) {
        setFileError(res.error || "Не удалось загрузить файл скилла.");
        return;
      }

      const txt = res.data.content ?? "";
      setContent(txt);
      setSavedContent(txt);
      setIsMain(Boolean(res.data.is_main));
      setWarnings(res.data.frontmatter_warnings || []);
      setLinks(res.data.links || []);
      setFileLoaded(true);
      setSaveStatus("Сохранено");
    },
    [demoMode, onUnauthorized]
  );

  useEffect(() => {
    void loadSkillsList();
    void loadFile("MAIN.md");
  }, [loadSkillsList, loadFile]);

  const requestOpenFile = (targetPath: string) => {
    if (targetPath === activePath) {
      setMobileEditorOpen(true);
      return;
    }
    if (isDirty) {
      setUnsavedErr("");
      setUnsavedTargetPath(targetPath);
    } else {
      setMobileEditorOpen(true);
      void loadFile(targetPath);
    }
  };

  const handleSave = async (): Promise<boolean> => {
    if (!fileLoaded || saving) return false;
    setSaving(true);
    setSaveError("");
    setSaveStatus("Сохранение…");

    const res = await apiFetch<{
      ok?: boolean;
      is_main?: boolean;
      reload_recommended?: boolean;
      frontmatter_warnings?: string[];
      links?: SkillLink[];
      error?: string;
    }>("/api/skills/file", {
      method: "PUT",
      body: { path: activePath, content },
      demoMode,
      onUnauthorized,
    });

    setSaving(false);
    if (!res.ok || res.data?.ok === false) {
      setSaveError(res.error || "Ошибка сохранения");
      setSaveStatus("Не сохранено");
      return false;
    }

    setSavedContent(content);
    setSaveStatus("Сохранено");
    if (typeof res.data?.reload_recommended === "boolean") {
      setReloadRecommended(res.data.reload_recommended);
    }
    setWarnings(res.data?.frontmatter_warnings || []);
    setLinks(res.data?.links || []);
    return true;
  };

  const handleInsertLink = () => {
    if (!selectedLinkSlug) return;
    const snippet = `[${selectedLinkSlug}](./${selectedLinkSlug}/SKILL.md)`;
    const el = textareaRef.current;
    if (!el) {
      setContent((c) => `${c}\n${snippet}`);
      return;
    }
    const start = el.selectionStart ?? content.length;
    const end = el.selectionEnd ?? content.length;
    const next = content.slice(0, start) + snippet + content.slice(end);
    setContent(next);
    setSaveStatus("Есть изменения");
    requestAnimationFrame(() => {
      el.focus();
      el.setSelectionRange(start + snippet.length, start + snippet.length);
    });
  };

  const handleCreateSkill = async (e: React.FormEvent) => {
    e.preventDefault();
    const slug = newSlug.trim();
    if (!SLUG_RE.test(slug)) {
      setCreateErr("Slug: только a-z, 0-9, -, _ и должен начинаться с буквы/цифры.");
      return;
    }
    setCreateBusy(true);
    setCreateErr("");
    const res = await apiFetch<{
      ok?: boolean;
      skill?: { path: string };
      error?: string;
    }>("/api/skills/create", {
      method: "POST",
      body: {
        slug,
        name: newName.trim() || null,
        description: newDesc.trim() || null,
      },
      demoMode,
      onUnauthorized,
    });
    setCreateBusy(false);
    if (!res.ok || res.data?.ok === false) {
      setCreateErr(res.error || "Не удалось создать скилл");
      return;
    }
    setCreateOpen(false);
    setNewSlug("");
    setNewName("");
    setNewDesc("");
    await loadSkillsList();
    if (res.data?.skill?.path) {
      setMobileEditorOpen(true);
      void loadFile(res.data.skill.path);
    }
  };

  const handleDeleteSkill = async () => {
    if (isMain || deleteBusy) return;
    setDeleteBusy(true);
    setDeleteErr("");
    const res = await apiFetch<{ ok?: boolean; error?: string }>(
      `/api/skills/file?path=${encodeURIComponent(activePath)}`,
      {
        method: "DELETE",
        demoMode,
        onUnauthorized,
      }
    );
    setDeleteBusy(false);
    if (!res.ok || res.data?.ok === false) {
      setDeleteErr(res.error || "Не удалось удалить файл");
      return;
    }
    setDeleteOpen(false);
    await loadSkillsList();
    void loadFile("MAIN.md");
  };

  const openReloadModal = async () => {
    setReloadOpen(true);
    setReloadPhase("idle");
    setReloadWarnings([]);
    setReloadResultText("");
    setReloadErr("");
    setReloadStatusLoading(true);
    const res = await apiFetch<{
      is_busy?: boolean;
      realtime_active?: boolean;
      active_background_tasks?: number;
    }>("/api/opencode/reload-status", { demoMode, onUnauthorized });
    setReloadStatusLoading(false);
    if (res.ok && res.data) {
      const w: string[] = [];
      if (res.data.is_busy) w.push("OpenCode сейчас обрабатывает запрос.");
      if (res.data.realtime_active) w.push("Активна Realtime-сессия (WebSocket).");
      if ((res.data.active_background_tasks || 0) > 0) {
        w.push(`Активных фоновых задач: ${res.data.active_background_tasks}.`);
      }
      setReloadWarnings(w);
    }
  };

  const runOpencodeReload = async () => {
    setReloadPhase("running");
    setReloadErr("");
    setReloadResultText("");
    const res = await apiFetch<{
      ok?: boolean;
      skills_verified?: boolean;
      loaded_skills?: unknown[];
      warnings?: string[];
      error?: string;
    }>("/api/opencode/reload", { method: "POST", demoMode, onUnauthorized });

    if (res.ok && res.data?.ok === true && res.data?.skills_verified === true) {
      setReloadPhase("success");
      setReloadRecommended(false);
      const count = res.data.loaded_skills?.length ?? 0;
      setReloadResultText(`OpenCode перезагружен. Загружено скиллов: ${count}.`);
    } else {
      setReloadPhase("error");
      setReloadErr(
        res.error ||
          (res.data?.warnings?.join("; ") || "Перезагрузка не подтвердила скиллы.")
      );
    }
  };

  return (
    <div className="grid grid-cols-1 gap-[var(--page-gap)] lg:grid-cols-12">
      {/* Left: Skills List (hidden on mobile when editor is open) */}
      <div className={`lg:col-span-4 ${mobileEditorOpen ? "hidden lg:block" : "block"}`}>
        <Card
          label="OPENCODE SKILLS"
          title="Библиотека скиллов"
          action={
            <Button
              variant="primary"
              size="s"
              icon="plus"
              onClick={() => {
                setCreateErr("");
                setCreateOpen(true);
              }}
            >
              Новый
            </Button>
          }
        >
          {listLoading && (
            <div className="text-xs text-[var(--text-3)]">Загрузка скиллов…</div>
          )}
          {listError && (
            <div className="rounded-[4px] border border-[var(--negative)] bg-[var(--negative-tint)] p-3 text-xs text-[var(--negative)]">
              <div>{listError}</div>
              <Button
                variant="secondary"
                size="s"
                style={{ marginTop: 8 }}
                onClick={() => void loadSkillsList()}
              >
                Повторить
              </Button>
            </div>
          )}

          <div className="space-y-2">
            <button
              type="button"
              onClick={() => requestOpenFile("MAIN.md")}
              className="w-full cursor-pointer rounded-[6px] border p-3 text-left transition"
              style={{
                background:
                  activePath === "MAIN.md" ? "var(--accent-tint)" : "var(--surface-panel)",
                borderColor:
                  activePath === "MAIN.md" ? "var(--signal-orange)" : "var(--border-hair)",
              }}
            >
              <div className="flex items-center justify-between gap-2">
                <span className="flex items-center gap-2 text-sm font-semibold text-[var(--text-1)]">
                  <Icon name="file" size={16} color="var(--signal-orange)" />
                  Основной скилл
                </span>
                <Badge tone="ink">MAIN</Badge>
              </div>
              <div className="mt-1 font-mono text-[11px] text-[var(--text-3)]">MAIN.md</div>
            </button>

            {skills.length === 0 && !listLoading && (
              <div className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-4 text-xs text-[var(--text-3)]">
                Соседних скиллов пока нет. Создайте новый скилл, чтобы расширить возможности OpenCode.
              </div>
            )}

            {skills.map((s) => (
              <button
                key={s.path}
                type="button"
                onClick={() => requestOpenFile(s.path)}
                className="w-full cursor-pointer rounded-[6px] border p-3 text-left transition"
                style={{
                  background:
                    activePath === s.path ? "var(--accent-tint)" : "var(--surface-panel)",
                  borderColor:
                    activePath === s.path ? "var(--signal-orange)" : "var(--border-hair)",
                }}
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="truncate text-sm font-medium text-[var(--text-1)]">
                    {s.name || s.slug}
                  </span>
                  {s.frontmatter_valid === false && (
                    <Badge tone="accent">Frontmatter</Badge>
                  )}
                </div>
                <div className="mt-0.5 font-mono text-[11px] text-[var(--text-3)]">
                  {s.path}
                </div>
                {s.description && (
                  <p className="mt-1 line-clamp-2 text-xs text-[var(--text-2)]">
                    {s.description}
                  </p>
                )}
              </button>
            ))}
          </div>
        </Card>
      </div>

      {/* Right: Editor (full-screen on mobile when selected) */}
      <div className={`lg:col-span-8 ${mobileEditorOpen ? "block" : "hidden lg:block"}`}>
        <Card
          label={activePath}
          title={
            <span className="flex items-center gap-2">
              <button
                type="button"
                onClick={() => setMobileEditorOpen(false)}
                className="inline-flex cursor-pointer items-center gap-1 text-xs font-semibold text-[var(--signal-orange)] lg:hidden"
              >
                <Icon name="arrow-left" size={14} />
                Скиллы
              </button>
              <span>{isMain ? "Основной скилл" : activePath}</span>
            </span>
          }
          action={
            <div className="flex flex-wrap items-center gap-2">
              {reloadRecommended && (
                <Badge tone="accent" led>
                  Нужен релоуд
                </Badge>
              )}
              <Button
                variant={reloadRecommended ? "primary" : "secondary"}
                size="s"
                icon="reload"
                onClick={() => void openReloadModal()}
              >
                Перезагрузить OpenCode
              </Button>
            </div>
          }
        >
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div className="flex items-center gap-2.5">
              <Button
                variant="primary"
                size="m"
                icon="save"
                disabled={!fileLoaded || saving || !isDirty}
                onClick={() => void handleSave()}
              >
                Сохранить
              </Button>
              <span className="text-xs text-[var(--text-3)]" aria-live="polite">
                {isDirty ? "Есть несохранённые изменения" : saveStatus}
              </span>
              {saveError && (
                <span className="text-xs text-[var(--negative)]" role="alert">
                  {saveError}
                </span>
              )}
            </div>

            {!isMain && (
              <Button
                variant="secondary"
                size="s"
                icon="trash"
                onClick={() => {
                  setDeleteErr("");
                  setDeleteOpen(true);
                }}
              >
                Удалить
              </Button>
            )}
          </div>

          {!isMain && warnings.length > 0 && (
            <div
              className="rounded-[6px] border p-3 text-xs"
              style={{
                background: "var(--accent-tint)",
                borderColor: "var(--signal-orange)",
                color: "var(--text-1)",
              }}
            >
              <div className="flex items-center gap-1.5 font-semibold">
                <Icon name="warning-box" size={14} color="var(--signal-orange)" />
                Предупреждения frontmatter:
              </div>
              <ul className="mt-1 list-disc pl-4">
                {warnings.map((w, i) => (
                  <li key={i}>{w}</li>
                ))}
              </ul>
            </div>
          )}

          {isMain && skills.length > 0 && (
            <div className="flex flex-wrap items-end gap-2">
              <div className="min-w-[200px] max-w-[260px] flex-1">
                <Select
                  label="Скилл для ссылки"
                  value={selectedLinkSlug}
                  options={skills.map((s) => s.slug)}
                  onChange={(e) => setSelectedLinkSlug(e.target.value)}
                />
              </div>
              <Button variant="secondary" size="m" icon="link" onClick={handleInsertLink}>
                Вставить ссылку
              </Button>
            </div>
          )}

          {fileLoading && (
            <div className="text-xs text-[var(--text-3)]">Загрузка файла…</div>
          )}
          {fileError && (
            <div className="rounded-[4px] border border-[var(--negative)] bg-[var(--negative-tint)] p-3 text-xs text-[var(--negative)]">
              {fileError}
            </div>
          )}

          <textarea
            ref={textareaRef}
            rows={18}
            spellCheck={false}
            value={content}
            disabled={!fileLoaded}
            onChange={(e) => {
              setContent(e.target.value);
              setSaveStatus("Есть изменения");
            }}
            aria-label="Содержимое файла скилла"
            className="andeus-field font-mono text-xs leading-relaxed"
          />

          {links.length > 0 && (
            <div className="space-y-1.5">
              <div className="andeus-label">Ссылки в файле</div>
              <div className="flex flex-wrap gap-2">
                {links.map((lk, idx) => (
                  <Button
                    key={`${lk.target_path}-${idx}`}
                    variant="secondary"
                    size="s"
                    icon="link"
                    disabled={!lk.exists}
                    onClick={() => lk.exists && requestOpenFile(lk.target_path)}
                  >
                    {lk.label || lk.slug || lk.target_path}
                    {!lk.exists && " (нет)"}
                  </Button>
                ))}
              </div>
            </div>
          )}
        </Card>
      </div>

      {/* Create Skill Dialog */}
      <Dialog
        open={createOpen}
        onClose={() => setCreateOpen(false)}
        title="НОВЫЙ СКИЛЛ"
        width={460}
        actions={
          <div className="flex justify-end gap-2">
            <Button variant="secondary" onClick={() => setCreateOpen(false)}>
              Отмена
            </Button>
            <Button
              variant="primary"
              disabled={createBusy}
              onClick={(e) => void handleCreateSkill(e)}
            >
              Создать
            </Button>
          </div>
        }
      >
        <form onSubmit={handleCreateSkill} className="w-full space-y-3">
          <Input
            label="Slug (папка, латиница в нижнем регистре)"
            value={newSlug}
            onChange={setNewSlug}
            placeholder="naprimer-home-lights"
            required
          />
          <Input
            label="Название (необязательно)"
            value={newName}
            onChange={setNewName}
            placeholder="home-lights"
          />
          <div>
            <label className="andeus-label">Описание</label>
            <textarea
              rows={3}
              className="andeus-field"
              value={newDesc}
              onChange={(e) => setNewDesc(e.target.value)}
              placeholder="Когда OpenCode должен использовать скилл…"
            />
          </div>
          {createErr && (
            <div className="rounded-[4px] bg-[var(--negative-tint)] p-2.5 text-xs text-[var(--negative)]">
              {createErr}
            </div>
          )}
        </form>
      </Dialog>

      {/* Unsaved Changes Guard Dialog */}
      <Dialog
        open={Boolean(unsavedTargetPath)}
        onClose={() => setUnsavedTargetPath(null)}
        title="СОХРАНИТЬ ИЗМЕНЕНИЯ?"
        width={440}
        actions={
          <div className="flex flex-wrap justify-end gap-2">
            <Button variant="secondary" onClick={() => setUnsavedTargetPath(null)}>
              Остаться
            </Button>
            <Button
              variant="secondary"
              onClick={() => {
                const target = unsavedTargetPath!;
                setUnsavedTargetPath(null);
                setMobileEditorOpen(true);
                void loadFile(target);
              }}
            >
              Не сохранять
            </Button>
            <Button
              variant="primary"
              onClick={async () => {
                const ok = await handleSave();
                if (ok) {
                  const target = unsavedTargetPath!;
                  setUnsavedTargetPath(null);
                  setMobileEditorOpen(true);
                  void loadFile(target);
                } else {
                  setUnsavedErr("Не удалось сохранить изменения.");
                }
              }}
            >
              Сохранить
            </Button>
          </div>
        }
      >
        <div className="space-y-3 text-sm text-[var(--text-2)]">
          <p>В текущем файле есть несохранённые изменения. Сохранить их перед переходом?</p>
          {unsavedErr && (
            <div className="rounded-[4px] bg-[var(--negative-tint)] p-2.5 text-xs text-[var(--negative)]">
              {unsavedErr}
            </div>
          )}
        </div>
      </Dialog>

      {/* Delete Confirmation Dialog */}
      <Dialog
        open={deleteOpen}
        onClose={() => setDeleteOpen(false)}
        title="УДАЛИТЬ ФАЙЛ СКИЛЛА?"
        width={420}
        actions={
          <div className="flex justify-end gap-2">
            <Button variant="secondary" onClick={() => setDeleteOpen(false)}>
              Отмена
            </Button>
            <Button
              variant="primary"
              disabled={deleteBusy}
              onClick={() => void handleDeleteSkill()}
            >
              Удалить
            </Button>
          </div>
        }
      >
        <div className="space-y-3 text-sm text-[var(--text-2)]">
          <p>
            Файл <code className="font-mono">{activePath}</code> будет удалён с диска.
          </p>
          {deleteErr && (
            <div className="rounded-[4px] bg-[var(--negative-tint)] p-2.5 text-xs text-[var(--negative)]">
              {deleteErr}
            </div>
          )}
        </div>
      </Dialog>

      {/* OpenCode Reload Dialog */}
      <Dialog
        open={reloadOpen}
        onClose={reloadPhase === "running" ? undefined : () => setReloadOpen(false)}
        title="ПЕРЕЗАГРУЗИТЬ OPENCODE?"
        width={460}
        actions={
          <div className="flex justify-end gap-2">
            {reloadPhase === "idle" && (
              <>
                <Button variant="secondary" onClick={() => setReloadOpen(false)}>
                  Отмена
                </Button>
                <Button variant="primary" onClick={() => void runOpencodeReload()}>
                  Перезагрузить
                </Button>
              </>
            )}
            {reloadPhase === "success" && (
              <Button variant="primary" onClick={() => setReloadOpen(false)}>
                Готово
              </Button>
            )}
            {reloadPhase === "error" && (
              <>
                <Button variant="secondary" onClick={() => setReloadOpen(false)}>
                  Закрыть
                </Button>
                <Button variant="primary" onClick={() => void runOpencodeReload()}>
                  Повторить
                </Button>
              </>
            )}
          </div>
        }
      >
        <div className="space-y-3 text-sm text-[var(--text-2)]">
          <p>OpenCode перечитает сохранённые скиллы и обновит рабочую среду.</p>
          {reloadStatusLoading && (
            <div className="text-xs text-[var(--text-3)]">
              Проверка текущего состояния OpenCode…
            </div>
          )}
          {reloadWarnings.length > 0 && (
            <div className="rounded-[4px] border border-[var(--signal-orange)] bg-[var(--accent-tint)] p-3 text-xs text-[var(--text-1)]">
              {reloadWarnings.map((w, i) => (
                <div key={i}>• {w}</div>
              ))}
            </div>
          )}
          {reloadPhase === "running" && (
            <div className="flex items-center gap-2 text-xs font-semibold text-[var(--signal-orange)]">
              <span className="inline-block animate-spin">
                <Icon name="reload" size={14} />
              </span>
              Перезагрузка…
            </div>
          )}
          {reloadResultText && (
            <div className="rounded-[4px] bg-[var(--positive-tint)] p-3 text-xs text-[var(--positive)]">
              {reloadResultText}
            </div>
          )}
          {reloadErr && (
            <div className="rounded-[4px] bg-[var(--negative-tint)] p-3 text-xs text-[var(--negative)]">
              {reloadErr}
            </div>
          )}
        </div>
      </Dialog>
    </div>
  );
}
