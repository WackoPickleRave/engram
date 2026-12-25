import React, { useCallback, useEffect, useState } from "react";
import { Badge, Button, Card, Dialog, IconButton, Input } from "@/andeus";
import { apiFetch } from "@/lib/api";
import type { BrowserCredential, BrowserCredentialMatch } from "@/types/engram";

const ERROR_TEXT: Record<string, string> = {
  invalid_domain: "Некорректный домен. Пример: github.com или https://lk.example.ru/login",
  invalid_login: "Укажите логин (до 256 символов)",
  invalid_password: "Укажите пароль (до 1024 символов)",
  invalid_note: "Комментарий слишком длинный (до 500 символов)",
  invalid_url: "Некорректный адрес",
  duplicate: "Запись с таким доменом и логином уже есть",
  password_required_for_domain_change:
    "При смене домена нужно заново ввести пароль: сохранённый пароль нельзя перенести на другой сайт",
  not_found: "Запись не найдена — обновите список",
  vault_unavailable: "Сейф недоступен: файл повреждён или нет доступа (подробности в логах browser-audio-bridge)",
  vault_write_failed: "Не удалось сохранить сейф (подробности в логах browser-audio-bridge)",
  browser_bridge_unavailable: "browser-audio-bridge недоступен",
  demo_mode: "Недоступно в демо-режиме",
};

function errorText(code?: string): string {
  if (!code) return "Неизвестная ошибка";
  return ERROR_TEXT[code] || code;
}

function formatUpdated(value: string | null): string {
  if (!value) return "";
  const d = new Date(value);
  return Number.isNaN(d.getTime()) ? "" : d.toLocaleString("ru-RU", { dateStyle: "short", timeStyle: "short" });
}

function normalizeHostPreview(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return "";
  try {
    const withScheme = /^[a-z][a-z0-9+.-]*:\/\//i.test(trimmed) || trimmed.startsWith("//")
      ? trimmed
      : `//${trimmed}`;
    const host = new URL(withScheme, "https://placeholder.invalid").hostname;
    return host.toLowerCase().replace(/\.$/, "");
  } catch {
    return trimmed.toLowerCase().replace(/\.$/, "");
  }
}

interface Draft {
  id: string | null;
  domain: string;
  originalDomain: string;
  login: string;
  password: string;
  note: string;
}

const EMPTY_DRAFT: Draft = { id: null, domain: "", originalDomain: "", login: "", password: "", note: "" };

export function CredentialsView({
  demoMode,
  isDemoActive,
  onUnauthorized,
  embedded = false,
}: {
  demoMode: boolean;
  isDemoActive: boolean;
  onUnauthorized: () => void;
  embedded?: boolean;
}) {
  const [entries, setEntries] = useState<BrowserCredential[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [listError, setListError] = useState("");

  const [draft, setDraft] = useState<Draft | null>(null);
  const [draftError, setDraftError] = useState("");
  const [saving, setSaving] = useState(false);

  const [toDelete, setToDelete] = useState<BrowserCredential | null>(null);
  const [deleting, setDeleting] = useState(false);

  const [checkUrl, setCheckUrl] = useState("");
  const [checkResult, setCheckResult] = useState<BrowserCredentialMatch | null>(null);
  const [checkError, setCheckError] = useState("");
  const [showEmbeddedTools, setShowEmbeddedTools] = useState(false);

  const load = useCallback(async () => {
    if (isDemoActive) {
      setEntries([]);
      setLoaded(true);
      return;
    }
    const res = await apiFetch<{ ok?: boolean; entries?: BrowserCredential[]; error?: string }>(
      "/api/browser/credentials",
      { demoMode, onUnauthorized }
    );
    setLoaded(true);
    if (res.ok && Array.isArray(res.data?.entries)) {
      setEntries(res.data!.entries!);
      setListError("");
    } else if (!res.unauthorized) {
      setListError(errorText(res.data?.error || res.error));
    }
  }, [demoMode, isDemoActive, onUnauthorized]);

  useEffect(() => {
    void load();
  }, [load]);

  const closeDraft = () => {
    // Drop the typed password from memory as soon as the dialog closes.
    setDraft(null);
    setDraftError("");
  };

  const domainChanged = Boolean(
    draft?.id &&
      normalizeHostPreview(draft.domain) !== normalizeHostPreview(draft.originalDomain)
  );

  const saveDraft = async (e?: React.FormEvent) => {
    e?.preventDefault();
    if (!draft || saving) return;
    if (!draft.domain.trim() || !draft.login.trim()) {
      setDraftError("Заполните домен и логин");
      return;
    }
    if ((!draft.id || domainChanged) && !draft.password) {
      setDraftError(
        draft.id ? errorText("password_required_for_domain_change") : "Укажите пароль"
      );
      return;
    }
    setSaving(true);
    const body: Record<string, string> = {
      domain: draft.domain.trim(),
      login: draft.login.trim(),
      note: draft.note.trim(),
    };
    if (draft.password) body.password = draft.password;
    const res = await apiFetch<{ ok?: boolean; error?: string }>(
      draft.id ? `/api/browser/credentials/${encodeURIComponent(draft.id)}` : "/api/browser/credentials",
      { method: draft.id ? "PUT" : "POST", body, demoMode, onUnauthorized }
    );
    setSaving(false);
    if (res.ok) {
      closeDraft();
      setCheckResult(null);
      void load();
    } else if (!res.unauthorized) {
      setDraftError(errorText(res.data?.error || res.error));
    }
  };

  const confirmDelete = async () => {
    if (!toDelete || deleting) return;
    setDeleting(true);
    const res = await apiFetch<{ ok?: boolean; error?: string }>(
      `/api/browser/credentials/${encodeURIComponent(toDelete.id)}`,
      { method: "DELETE", demoMode, onUnauthorized }
    );
    setDeleting(false);
    if (res.ok || res.status === 404) {
      setToDelete(null);
      setCheckResult(null);
      void load();
    } else if (!res.unauthorized) {
      setListError(errorText(res.data?.error || res.error));
      setToDelete(null);
    }
  };

  const runCheck = async (e?: React.FormEvent) => {
    e?.preventDefault();
    const url = checkUrl.trim();
    if (!url) return;
    const res = await apiFetch<BrowserCredentialMatch>(
      `/api/browser/credentials/match?url=${encodeURIComponent(url)}`,
      { demoMode, onUnauthorized }
    );
    if (res.ok && res.data) {
      setCheckResult(res.data);
      setCheckError("");
    } else if (!res.unauthorized) {
      setCheckResult(null);
      setCheckError(errorText(res.data?.error || res.error));
    }
  };

  const matchedIds = new Set((checkResult?.entries || []).map((x) => x.id));

  return (
    <div
      className={
        embedded
          ? "flex flex-col gap-[var(--page-gap)]"
          : "grid grid-cols-1 gap-[var(--page-gap)] lg:grid-cols-[minmax(0,2fr)_minmax(0,1fr)]"
      }
    >
      <Card
        label="СЕЙФ УЧЁТНЫХ ДАННЫХ"
        title={embedded ? "Пароли для сайтов" : undefined}
        action={
          <div className="flex items-center gap-1.5">
            {embedded && (
              <Button
                variant="secondary"
                size="s"
                icon="search"
                onClick={() => setShowEmbeddedTools((v) => !v)}
              >
                {showEmbeddedTools ? "Скрыть" : "Проверка"}
              </Button>
            )}
            <Button
              variant="primary"
              size="s"
              icon="plus"
              disabled={isDemoActive}
              onClick={() => setDraft({ ...EMPTY_DRAFT })}
            >
              Добавить
            </Button>
          </div>
        }
      >
        <div className="space-y-2">
          {listError && <div className="text-xs text-[var(--negative,#c0392b)]">{listError}</div>}
          {loaded && !listError && entries.length === 0 && (
            <div className="text-xs text-[var(--text-3)]">
              {isDemoActive ? "Недоступно в демо-режиме" : "Пока пусто. Добавьте первый сайт."}
            </div>
          )}
          {entries.map((item) => (
            <div
              key={item.id}
              className="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] px-3 py-2 text-xs"
            >
              <div className="min-w-0">
                <div className="flex items-center gap-1.5 font-semibold text-[var(--text-1)]">
                  <span className="truncate">{item.domain}</span>
                  {matchedIds.has(item.id) && <Badge tone="positive">Подходит</Badge>}
                </div>
                <div className="truncate text-[var(--text-2)]">{item.login}</div>
                {(item.note || item.updated_at) && (
                  <div className="truncate text-[var(--text-3)]">
                    {[item.note, formatUpdated(item.updated_at)].filter(Boolean).join(" · ")}
                  </div>
                )}
              </div>
              <div className="flex items-center gap-1.5">
                <IconButton
                  icon="edit"
                  label="Изменить"
                  round
                  size="s"
                  disabled={isDemoActive}
                  onClick={() =>
                    setDraft({
                      id: item.id,
                      domain: item.domain,
                      originalDomain: item.domain,
                      login: item.login,
                      password: "",
                      note: item.note || "",
                    })
                  }
                />
                <IconButton
                  icon="trash"
                  label="Удалить"
                  round
                  size="s"
                  disabled={isDemoActive}
                  onClick={() => setToDelete(item)}
                />
              </div>
            </div>
          ))}
        </div>
        {embedded && showEmbeddedTools && (
          <div className="mt-3 space-y-2 border-t border-[var(--border-hair)] pt-3">
            <form onSubmit={runCheck} className="flex flex-wrap items-center gap-2">
              <div className="min-w-0 flex-1">
                <Input
                  placeholder="https://git.example.com/login"
                  value={checkUrl}
                  onChange={setCheckUrl}
                  disabled={isDemoActive}
                />
              </div>
              <Button
                type="submit"
                variant="secondary"
                size="s"
                icon="search"
                disabled={isDemoActive || !checkUrl.trim()}
              >
                Проверить
              </Button>
            </form>
            {checkError && <div className="text-xs text-[var(--text-3)]">{checkError}</div>}
            {checkResult && (
              <div className="text-xs text-[var(--text-2)]">
                {checkResult.matched_domain ? (
                  <>
                    <span className="font-semibold text-[var(--text-1)]">{checkResult.host}</span> →{" "}
                    <span className="font-semibold text-[var(--text-1)]">{checkResult.matched_domain}</span>:{" "}
                    {(checkResult.entries || []).map((x) => x.login).join(", ")}
                    {(checkResult.entries || []).length > 1 && " (OpenCode спросит, какой логин использовать)"}
                  </>
                ) : (
                  <>Для {checkResult.host} записей нет — OpenCode попросит войти вручную через noVNC.</>
                )}
              </div>
            )}
            <div className="text-[11px] text-[var(--text-3)]">
              Домен покрывает поддомены; пароли вводит сам браузерный мост только на совпадающем домене и нигде не показывает.
            </div>
          </div>
        )}
      </Card>

      {!embedded && (
      <div className="flex flex-col gap-[var(--page-gap)]">
        <Card label="ПРОВЕРКА АДРЕСА">
          <form onSubmit={runCheck} className="space-y-2">
            <Input
              placeholder="https://git.example.com/login"
              value={checkUrl}
              onChange={setCheckUrl}
              disabled={isDemoActive}
            />
            <Button type="submit" variant="secondary" size="s" icon="search" disabled={isDemoActive || !checkUrl.trim()}>
              Какие креды подставит OpenCode
            </Button>
          </form>
          {checkError && <div className="pt-2 text-xs text-[var(--text-3)]">{checkError}</div>}
          {checkResult && (
            <div className="pt-2 text-xs text-[var(--text-2)]">
              {checkResult.matched_domain ? (
                <>
                  <span className="font-semibold text-[var(--text-1)]">{checkResult.host}</span> → запись{" "}
                  <span className="font-semibold text-[var(--text-1)]">{checkResult.matched_domain}</span>:{" "}
                  {(checkResult.entries || []).map((x) => x.login).join(", ")}
                  {(checkResult.entries || []).length > 1 && " (OpenCode спросит, какой логин использовать)"}
                </>
              ) : (
                <>Для {checkResult.host} подходящих записей нет — OpenCode попросит войти вручную через noVNC.</>
              )}
            </div>
          )}
        </Card>

        <Card label="КАК ЭТО РАБОТАЕТ" variant="inset">
          <ul className="list-disc space-y-1 pl-4 text-xs text-[var(--text-3)]">
            <li>Домен покрывает все поддомены; выбирается самая точная запись (iam.example.com важнее example.com).</li>
            <li>OpenCode видит только домен, логин и комментарий. Пароль вводит в поле сам браузерный мост и сразу отправляет форму.</li>
            <li>Пароль вводится только на совпадающем домене и только в поле типа «пароль».</li>
            <li>Сохранённые пароли не показываются нигде — даже здесь. Чтобы заменить пароль, введите новый.</li>
          </ul>
        </Card>
      </div>
      )}

      <Dialog
        open={Boolean(draft)}
        onClose={closeDraft}
        title={draft?.id ? "ИЗМЕНИТЬ ЗАПИСЬ" : "НОВАЯ ЗАПИСЬ"}
        icon="lock"
        width={460}
        actions={
          <div className="flex justify-end gap-2">
            <Button variant="secondary" onClick={closeDraft}>
              Отмена
            </Button>
            <Button variant="primary" icon="save" disabled={saving} onClick={() => void saveDraft()}>
              Сохранить
            </Button>
          </div>
        }
      >
        {draft && (
          <form onSubmit={saveDraft} className="w-full space-y-3" autoComplete="off">
            <Input
              label="Домен"
              hint="Например github.com — подходит и для gist.github.com"
              value={draft.domain}
              onChange={(v) => setDraft({ ...draft, domain: v })}
              placeholder="example.com"
              autoComplete="off"
              required
            />
            <Input
              label="Логин"
              value={draft.login}
              onChange={(v) => setDraft({ ...draft, login: v })}
              placeholder="user@example.com"
              autoComplete="off"
              required
            />
            <Input
              label="Пароль"
              type="password"
              hint={
                !draft.id
                  ? undefined
                  : domainChanged
                    ? "Домен изменён — введите пароль заново"
                    : "Оставьте пустым, чтобы не менять"
              }
              value={draft.password}
              onChange={(v) => setDraft({ ...draft, password: v })}
              placeholder={draft.id && !domainChanged ? "••••••••" : ""}
              autoComplete="new-password"
              required={!draft.id || domainChanged}
            />
            <Input
              label="Комментарий"
              value={draft.note}
              onChange={(v) => setDraft({ ...draft, note: v })}
              placeholder="рабочий аккаунт (необязательно)"
              autoComplete="off"
            />
            {draftError && <div className="text-xs text-[var(--negative,#c0392b)]">{draftError}</div>}
            <button type="submit" hidden aria-hidden="true" />
          </form>
        )}
      </Dialog>

      <Dialog
        open={Boolean(toDelete)}
        onClose={() => setToDelete(null)}
        title="УДАЛИТЬ ЗАПИСЬ?"
        icon="trash"
        width={420}
        actions={
          <div className="flex justify-end gap-2">
            <Button variant="secondary" onClick={() => setToDelete(null)}>
              Отмена
            </Button>
            <Button variant="ink" icon="trash" disabled={deleting} onClick={() => void confirmDelete()}>
              Удалить
            </Button>
          </div>
        }
      >
        {toDelete && (
          <div className="text-sm text-[var(--text-2)]">
            {toDelete.login} на {toDelete.domain}
          </div>
        )}
      </Dialog>
    </div>
  );
}
