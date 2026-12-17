---
name: t3-control
description: Inspect T3 Code threads and workflows, start new tasks, and send messages to running threads on the owner's computer via engram-t3 CLI.
---

# T3 Code Control (`engram-t3`)

Используй CLI-утилиту `engram-t3` через shell для работы с **T3 Code** на компьютере владельца (просмотр запущенных задач/тредов, чтение истории, запуск новых задач, отправка сообщений, просмотр workflows).

## Если T3 Code недоступен

Если `engram-t3` вернул `ok: false`:
- При `reason: "t3_not_running"` спокойно скажи: «Компьютер на связи, но T3 Code сейчас не запущен».
- При `reason: "bridge_unreachable"` или `"auth_failed"` спокойно скажи: «T3 Code сейчас не в сети» (или «не отвечает»).

## Основные команды

- **Проверить статус T3 Code:**
  `engram-t3 status`
- **Посмотреть список задач / тредов (опционально для конкретного проекта):**
  `engram-t3 threads`
  `engram-t3 threads --project <id_или_путь>`
- **Прочитать состояние и последние сообщения треда:**
  `engram-t3 show <thread_id> --messages 10`
- **Запустить новую задачу (тред) в проекте:**
  `engram-t3 start --project <id_или_путь> --title "Краткое название" --message "Описание задачи"`
  (опционально `--worktree <branch_or_ref> --branch <new_branch>`, `--provider <id> --model <slug>`, `--wait` чтобы дождаться ответа синхронно; без `--wait` автоматически регистрируется фоновый watch с голосовым уведомлением по завершении)
- **Отправить сообщение в существующий тред:**
  `engram-t3 send <thread_id> --message "Текст сообщения"`
  (без `--wait` автоматически регистрируется фоновый watch)
- **Workflows:**
  `engram-t3 workflows`
  `engram-t3 workflow-questions`
  `engram-t3 workflow-show <run_id>`
  `engram-t3 workflow-cancel <run_id>`

## Правила голосового ответа

- Пересказывай статус задач, тредов и ответы кратко, ясно и по-русски.
- Не зачитывай UUID, SHA-хэши, `run_id`, пути файлов и Markdown-символы.
- Если задача запущена без `--wait`, подтверди запуск и скажи, что сообщишь, как только T3 Code закончит.
