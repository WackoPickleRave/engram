# ENGRAM Deployment & Operations Runbook

ENGRAM работает на **Linux (`x86_64` / `aarch64`)** и **macOS (Apple Silicon)** полностью на CPU/ONNX **без NVIDIA CUDA** и **без Home Assistant**.

Единая конфигурация — `engram.yaml` (шаблон: [engram.example.yaml](../engram.example.yaml), JSON Schema: [engram.schema.json](../engram.schema.json)).

---

## 1. Быстрый деплой через CLI `./engram` (рекомендуется)

```bash
./engram setup   # выбор режима (hybrid / docker), сборка, systemd/launchd автозапуск
./engram doctor  # проверка Docker, OpenCode, зависимостей и Станции 2
./engram up      # запуск стека
./engram status  # статус хостовых и Docker-сервисов
./engram logs -f # логи
./engram down    # остановка
```

### Режим `hybrid` (host-first, рекомендуется для Linux-сервера)
- **На хосте:** `engram-core` (веб-сервер UI/API `:18099`, LAN TTS `:18095`, MCP-серверы, локальный `opencode serve` на `127.0.0.1:4096`) и по выбору `browser-audio-bridge` / `ml-worker`.
- **В Docker ([docker-compose.hybrid.yml](../docker-compose.hybrid.yml)):** `music-assistant`, `engram-qdrant` (`127.0.0.1:6333`), `engram-bark` (`127.0.0.1:8085`), и по умолчанию `engram-ml-worker` (`127.0.0.1:8093`).
- Автозапуск после перезагрузки: `systemd --user` (`~/.config/systemd/user/engram-*.service`). Для старта до входа по SSH выполните `sudo loginctl enable-linger $USER`.

### Режим `docker` (весь стек в Docker Compose)
- Запускает все 6 сервисов в Docker (`docker-compose.yml` + на Linux `docker-compose.linux.yml` с `network_mode: host` для `engram-core`), а на хосте автоматически поднимает `engram-t3-bridge` (если не отключён).
- Проверка статуса OpenCode в Docker-режиме (том `opencode_home`): `make opencode-status` (API-ключ задаётся в `engram.yaml` через `opencode.api_key` и инжектируется как `{env:OPENCODE_PROVIDER_API_KEY}` в `opencode.json`).

### Сейф учётных данных для браузера
- `./secrets/credentials.toml` — папка `secrets/` в `.gitignore` и `.dockerignore`, права на файл `600`. В Docker bind-mount **только** в `browser-audio-bridge` (`/var/lib/engram/credentials`); в `engram-core` (где работает OpenCode) её нет. Изменения из админки (**«Система → Пароли»**) сразу пишутся в этот файл, а ручные правки файла сразу видны в админке (комментарии при сохранении из админки не сохраняются).
- `make up` сам создаёт `./secrets` (`make secrets-dir`). Если запускаете `docker compose` напрямую на Linux, создайте папку заранее от своего пользователя: иначе Docker создаст её от root, и мост (uid 1000) не сможет сохранять записи (в логах будет предупреждение).
- Мост, запущенный вне Docker (режим `hybrid`), использует тот же `./secrets/credentials.toml` в корне репозитория (переопределяется `BROWSER_CREDENTIALS_FILE`). Изоляции от OpenCode в этом режиме нет: процессы работают под одним пользователем.
- Пароли не возвращаются ни одним API: OpenCode получает только домен и логин, а пароль вводит в поле сам мост (`browser_credentials_fill`). Файл не зашифрован — бэкапьте его как секрет.

> [!IMPORTANT]
> Задайте `server.web.admin_token` в `engram.yaml`: без него API сейфа, как и остальная админка, доступен без авторизации всем, у кого есть доступ к веб-порту.

---

## 2. Полезные команды

```bash
make check-config    # строгая валидация engram.yaml
make opencode-status # статус OpenCode runtime (/api/opencode/status)
make config-hybrid   # проверка docker-compose.yml + docker-compose.hybrid.yml
make config-linux    # проверка docker-compose.yml + docker-compose.linux.yml
make hygiene         # проверка репозитория на утечки LAN IP / секретов
make benchmark       # замер латентности локального VAD/STT/TTS
```

## 3. Утилиты Станции 2

- [deploy/scripts/station2_ssh_hardening.sh](scripts/station2_ssh_hardening.sh) — настройка SSH на Станции 2.
- [deploy/camilladsp/](camilladsp/) — сборка и деплой CamillaDSP + `room-calibrator` на Станцию 2 (`STATION_HOST=root@192.168.x.x ./deploy/camilladsp/deploy-station.sh`).
