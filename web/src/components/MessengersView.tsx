import React, { useCallback, useEffect, useState } from "react";
import { Badge, Button, Card, Dialog, IconButton, Input } from "@/andeus";
import { apiFetch } from "@/lib/api";
import type { MessengerEntry } from "@/types/engram";

const ERROR_TEXT: Record<string, string> = {
  invalid_id: "Некорректный идентификатор записи",
  invalid_name: "Укажите название мессенджера (до 80 символов)",
  invalid_url: "Некорректный адрес. Пример: https://web.telegram.org",
  invalid_note: "Заметка слишком длинная (до 500 символов)",
  duplicate: "Мессенджер с таким адресом уже есть в списке",
  not_found: "Запись не найдена — обновите список",
  write_failed: "Не удалось сохранить список мессенджеров",
  demo_mode: "Недоступно в демо-режиме",
};

const PRESET_GROUPS = [
  {
    label: "Личные и соцсети",
    items: [
      { name: "Telegram", url: "https://web.telegram.org" },
      { name: "WhatsApp", url: "https://web.whatsapp.com" },
      { name: "VK Мессенджер", url: "https://web.vk.me" },
      { name: "Discord", url: "https://discord.com/app" },
      { name: "LinkedIn", url: "https://www.linkedin.com/messaging/" },
      { name: "Messenger", url: "https://www.messenger.com" },
      { name: "Instagram", url: "https://www.instagram.com/direct/inbox/" },
      { name: "X", url: "https://x.com/messages" },
      { name: "Reddit", url: "https://chat.reddit.com" },
      { name: "Beeper", url: "https://app.beeper.com" },
      { name: "Steam Chat", url: "https://steamcommunity.com/chat" },
      { name: "MAX", url: "https://web.max.ru" },
    ],
  },
  {
    label: "Рабочие",
    items: [
      { name: "Slack", url: "https://app.slack.com/client" },
      { name: "Teams", url: "https://teams.microsoft.com" },
      { name: "Google Chat", url: "https://chat.google.com" },
      { name: "Element", url: "https://app.element.io" },
      { name: "eXpress", url: "https://corp.express" },
      { name: "Яндекс Мессенджер", url: "https://messenger.360.yandex.ru" },
      { name: "Пачка", url: "https://app.pachca.com" },
      { name: "Webex", url: "https://web.webex.com" },
      { name: "Zoom Chat", url: "https://app.zoom.us/wc/home" },
    ],
  },
];

function errorText(code?: string): string {
  if (!code) return "Неизвестная ошибка";
  return ERROR_TEXT[code] || code;
}

interface Draft {
  id: string | null;
  name: string;
  url: string;
  note: string;
}

const EMPTY_DRAFT: Draft = { id: null, name: "", url: "", note: "" };

export function MessengersView({
  demoMode,
  isDemoActive,
  onUnauthorized,
}: {
  demoMode: boolean;
  isDemoActive: boolean;
  onUnauthorized: () => void;
}) {
  const [entries, setEntries] = useState<MessengerEntry[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [listError, setListError] = useState("");

  const [draft, setDraft] = useState<Draft | null>(null);
  const [draftError, setDraftError] = useState("");
  const [saving, setSaving] = useState(false);

  const [toDelete, setToDelete] = useState<MessengerEntry | null>(null);
  const [deleting, setDeleting] = useState(false);

  const load = useCallback(async () => {
    if (isDemoActive) {
      setEntries([]);
      setLoaded(true);
      setListError("");
      return;
    }
    const res = await apiFetch<{ ok?: boolean; entries?: MessengerEntry[]; error?: string }>(
      "/api/messengers",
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
    setDraft(null);
    setDraftError("");
  };

  const saveDraft = async (e?: React.FormEvent) => {
    e?.preventDefault();
    if (!draft || saving) return;
    if (!draft.name.trim() || !draft.url.trim()) {
      setDraftError("Укажите название и адрес сайта");
      return;
    }
    setSaving(true);
    const body = {
      name: draft.name.trim(),
      url: draft.url.trim(),
      note: draft.note.trim(),
    };
    const res = await apiFetch<{ ok?: boolean; error?: string }>(
      draft.id ? `/api/messengers/${encodeURIComponent(draft.id)}` : "/api/messengers",
      { method: draft.id ? "PUT" : "POST", body, demoMode, onUnauthorized }
    );
    setSaving(false);
    if (res.ok) {
      closeDraft();
      void load();
    } else if (!res.unauthorized) {
      setDraftError(errorText(res.data?.error || res.error));
    }
  };

  const confirmDelete = async () => {
    if (!toDelete || deleting) return;
    setDeleting(true);
    const res = await apiFetch<{ ok?: boolean; error?: string }>(
      `/api/messengers/${encodeURIComponent(toDelete.id)}`,
      { method: "DELETE", demoMode, onUnauthorized }
    );
    setDeleting(false);
    if (res.ok || res.status === 404) {
      setToDelete(null);
      void load();
    } else if (!res.unauthorized) {
      setListError(errorText(res.data?.error || res.error));
      setToDelete(null);
    }
  };

  return (
    <div className="flex flex-col gap-[var(--page-gap)]">
      <Card
        label="ТОЛЬКО ЧТЕНИЕ"
        title="Мессенджеры"
        action={
          <Button
            variant="primary"
            size="s"
            icon="plus"
            disabled={isDemoActive}
            onClick={() => setDraft({ ...EMPTY_DRAFT })}
          >
            Добавить
          </Button>
        }
      >
        <div className="space-y-2">
          {listError && <div className="text-xs text-[var(--negative,#c0392b)]">{listError}</div>}
          {loaded && !listError && entries.length === 0 && (
            <div className="text-xs text-[var(--text-3)]">
              {isDemoActive
                ? "Недоступно в демо-режиме"
                : "Пока пусто. Добавьте веб-версии мессенджеров — OpenCode сможет только читать их."}
            </div>
          )}
          {entries.map((item) => (
            <div
              key={item.id}
              className="flex items-start justify-between gap-3 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] px-3 py-2 text-xs"
            >
              <div className="min-w-0 flex-1">
                <div className="flex items-center gap-1.5 font-semibold text-[var(--text-1)]">
                  <span className="truncate">{item.name}</span>
                  <Badge tone="neutral">Read-only</Badge>
                </div>
                <div className="truncate text-[var(--text-2)]">{item.url}</div>
                {item.note && (
                  <div className="break-words text-[var(--text-3)]">{item.note}</div>
                )}
              </div>
              <div className="flex shrink-0 items-center gap-1.5">
                <IconButton
                  icon="edit"
                  label="Изменить"
                  round
                  size="s"
                  disabled={isDemoActive}
                  onClick={() =>
                    setDraft({
                      id: item.id,
                      name: item.name,
                      url: item.url,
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
          <div className="pt-1 text-[11px] text-[var(--text-3)]">
            Изменения применяются сразу без перезагрузки OpenCode. По встроенному навыку{" "}
            <span className="font-mono">messengers</span> ассистент только читает чаты и ничего не
            отправляет и не меняет.
          </div>
        </div>
      </Card>

      <Dialog
        open={Boolean(draft)}
        onClose={closeDraft}
        title={draft?.id ? "ИЗМЕНИТЬ МЕССЕНДЖЕР" : "НОВЫЙ МЕССЕНДЖЕР"}
        icon="link"
        width={520}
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
            {!draft.id && (
              <div className="space-y-2">
                {PRESET_GROUPS.map((group) => (
                  <div key={group.label} className="space-y-1">
                    <div className="text-[11px] font-medium text-[var(--text-3)]">
                      {group.label}
                    </div>
                    <div className="flex flex-wrap gap-1.5">
                      {group.items.map((preset) => (
                        <Button
                          key={preset.url}
                          type="button"
                          variant="secondary"
                          size="s"
                          onClick={() =>
                            setDraft({
                              ...draft,
                              name: preset.name,
                              url: preset.url,
                            })
                          }
                        >
                          {preset.name}
                        </Button>
                      ))}
                    </div>
                  </div>
                ))}
              </div>
            )}
            <Input
              label="Название"
              value={draft.name}
              onChange={(v) => setDraft({ ...draft, name: v })}
              placeholder="Telegram"
              autoComplete="off"
              required
            />
            <Input
              label="Адрес в браузере"
              hint="Например https://web.telegram.org или адрес корпоративного Mattermost"
              value={draft.url}
              onChange={(v) => setDraft({ ...draft, url: v })}
              placeholder="https://web.telegram.org"
              autoComplete="off"
              required
            />
            <Input
              label="Заметка"
              value={draft.note}
              onChange={(v) => setDraft({ ...draft, note: v })}
              placeholder="личный аккаунт (необязательно)"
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
        title="УДАЛИТЬ МЕССЕНДЖЕР?"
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
            {toDelete.name} ({toDelete.url})
          </div>
        )}
      </Dialog>
    </div>
  );
}
