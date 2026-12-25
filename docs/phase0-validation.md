# Фаза 0: План стендовой валидации Pulsar на Яндекс Станции 2

> Цель: подтвердить на живой Яндекс Станции 2 (`station-midi / yandexmidi`, прошивка `0.369.1.46.4793639783.20261020.295`), что `Pulsar` закрывает требования ENGRAM к звуку, VQE, ducking, LED, кнопкам и сетевой изоляции — **до** начала написания прод-кода `engram-core`.
>
> **Внимание:** установка `Pulsar` останавливает штатный `maind` (Алиса отключается до отката).

---

## 1. Предусловия (проверить перед стартом)

1. **Бэкап стоковых файлов OTA сохранён:** в `backups/station2/` (игнорируется Git) лежат:
   - `device_ota_update.sh.orig`
   - `launch.json.orig`
   - `ota_script.pub.orig`
2. **Параметры Станции в `.env`:** `STATION_IP`, `STATION_MAC`, `STATION_SSH_PORT=2222`, `STATION_ADB_PORT=5555`.
3. **Защита от OTA активна и `Quasar-Unlock` снят с OpenWrt:**
   ```bash
   ssh -p "$STATION_SSH_PORT" "root@$STATION_IP" 'sh /data/opt/yandex-noupdate.sh status && cat /system/vendor/quasar/version_full'
   ```
   Ожидается: `updatesd убран`, `applier: заглушён`, `ota key: подменён`, версия `0.369.1.46.4793639783.20261020.295`.

---

## 2. Сетевая изоляция Станции 2 на OpenWrt

Закрываем Станции любой выход в WAN (IPv4 и IPv6), оставляя только LAN (общение с ENGRAM Server):

```sh
# На OpenWrt (подставить STATION_MAC из .env)
uci add firewall rule
uci set firewall.@rule[-1].name='ENGRAM-Station-Block-WAN'
uci set firewall.@rule[-1].src='lan'
uci set firewall.@rule[-1].dest='wan'
uci set firewall.@rule[-1].proto='all'
uci set firewall.@rule[-1].src_mac='<STATION_MAC>'
uci set firewall.@rule[-1].target='REJECT'
uci commit firewall && /etc/init.d/firewall reload
```

Проверка: со Станции `ping -c 1 1.1.1.1` и `ping -c 1 213.180.193.230` должны отклоняться, а связь с сервером ENGRAM / роутером в LAN — работать.

---

## 3. Установка Pulsar (`v0.7.0` или новее) с хоста (Linux / macOS)

```bash
mkdir -p /tmp/pulsar-install && cd /tmp/pulsar-install
# Выберите архив под вашу ОС/архитектуру (например pulsar-linux-x86_64.tar.gz, pulsar-linux-arm64.tar.gz или pulsar-macos-arm64.tar.gz)
curl -fLO https://github.com/Morvex885/pulsar/releases/latest/download/pulsar-<os>-<arch>.tar.gz
tar -xzf pulsar-<os>-<arch>.tar.gz && cd pulsar
./pulsar-install --list
./pulsar-install "$STATION_IP"
```

Ожидаемый результат:
- Станция определяется как `Yandex Station 2 (station-midi)`.
- Ставится `armhf`-бинарник `/data/pulsar/pulsar` и init-скрипт `/etc/init.d/S99zpulsar`.
- После запуска `maind` не запущен, а порты `6053` (ESPHome Native API) и `Sendspin` доступны в LAN.

---

## 4. Чек-лист проверки Go / No-Go (включая непроверенные пункты PR #58)

| # | Проверка | Как проверить | Критерий Go |
|---|---|---|---|
| 1 | **Старт без `maind` и чистый звук** | Перезагрузить Станцию; проверить `ps` (нет `maind`, есть `pulsar` и `hardvold`) и состояние `amixer -c 0 sget 'SPK mute'` / `Master Playback Volume` до и после первого воспроизведения | Звук есть сразу после ребута, `SPK mute` не глушит выход, громкость регулируется без рывков |
| 2 | **Сетевая изоляция** | На OpenWrt проверить `grep "src=$STATION_IP " /proc/net/nf_conntrack` (трафик в WAN = 0 пакетов, только LAN) | 0 успешных соединений наружу; `Pulsar` стабильно работает без интернета |
| 3 | **LED-панель `/dev/fb0` и кнопки** | Нажать сенсорные кнопки (`VOL+`, `VOL-`, `Action`), проверить индикацию состояния, яркость и реакцию на физический переключатель микрофона | Кнопки и LED-панель работают; при физическом mute микрофоны реально глушатся и горит красный индикатор |
| 4 | **VQE + локальный спотер (тишина)** | Произнести «Алиса» / «Яндекс» с расстояния 1–3 м; принять 16 kHz PCM по `aioesphomeapi` (или через `frontend_probe`) и прослушать запись | Чёткая речь без клиппинга; начало фразы не обрезано (проверить `spotter_get_unhandled_nbytes`) |
| 5 | **Sendspin + Music Assistant** | Запустить контейнер `ghcr.io/music-assistant/server` на сервере ENGRAM, убедиться, что плеер «Яндекс Станция 2 (Sendspin)» обнаружился автоматически, включить музыку | Чистое lossless-воспроизведение, регулировка громкости и локальные команды («тише», «громче», «пауза») работают |
| 6 | **Ducking + VQE поверх музыки (ключевой гейт!)** | Включить музыку по Sendspin на 60–80% громкости; сказать wake word и продиктовать фразу; одновременно проиграть тестовый WAV через канал `Announce` | Музыка плавно приглушается (не останавливается), в захваченном 16 kHz PCM музыка подавлена эхоподавлением (речь разборчива для STT), после `Announce` громкость музыки плавно возвращается |
| 7 | **Barge-in** | Во время длинного тестового `Announce` произнести wake word | Текущий `Announce` обрывается, открывается новый голосовой поток |
| 8 | **Earcons и стабильность** | Проверить наличие/воспроизведение earcons (`.mp3`/`.wav`) и аптайм без утечек памяти за 30+ минут | Нет падений, рестартов или утечки RAM (свободно > 150 МБ) |

### Решение по итогам Фазы 0
- **Go:** все пункты 1–7 пройдены (мелкие нюансы вроде earcons не блокируют) → переходим к реализации `engram-core` по [docs/tz-phase1.md](tz-phase1.md).
- **Conditional Go:** найден локальный баг в профиле `station-midi` (например, `SPK mute` или `Master` при старте) → фиксируем точечный патч/PR в `Pulsar`.
- **No-Go:** критический дефект VQE/звука `Pulsar` на Станции 2 → переходим на План B (`darkdarin/yandex-quasar`).

---

## 5. Полный откат на стоковую прошивку (если потребуется)

Выполняется по SSH на Станции 2:
```sh
/data/pulsar/ctl.sh disable && mount -o remount,rw / &&
  (
    removed=0
    rm -f /etc/init.d/S99zpulsar || removed=$?
    mount -o remount,ro / && [ "$removed" -eq 0 ]
  ) &&
  rm -rf /data/pulsar &&
  reboot
```
Затем при необходимости удалить правило `ENGRAM-Station-Block-WAN` на OpenWrt:
```sh
sec="$(uci show firewall | sed -n "s/^\(firewall\.[^.]*\)\.name='ENGRAM-Station-Block-WAN'$/\1/p" | head -n 1)"
[ -n "$sec" ] && uci delete "$sec" && uci commit firewall && /etc/init.d/firewall reload
```
*(Защита от OTA `yandex-noupdate.sh`, SSH и root при этом сохраняются.)*

---

## 6. Фактические результаты прогона Фазы 0 (2026-12-02)

**Статус:** **GO (техническая база подтверждена)**; остаётся добавить WAN-правило на OpenWrt и прогнать дневной акустический тест ducking/barge-in поверх громкой музыки.

### 6.1. Найденный и устранённый блокер Pulsar `v0.7.0` на Станции 2
- **Проблема:** в `Pulsar v0.7.0` (коммит `df2cc5a`, режим Bluetooth) скрипты `supervise.sh` и `ctl.sh` вызывают `stat -Lc '%d:%i'` и `stat -c ...`, но в BusyBox Станции 2 (`Buildroot 2020.02.1`) **нет апплета `stat`** (`sh: stat: not found`). Из-за этого `supervise.sh` падал на старте с ошибкой `could not identify /data/pulsar/pulsar`.
- **Решение:** установлен минимальный POSIX-шим `/usr/bin/stat` (на базе `/bin/ls -Lnid` + `/usr/bin/awk`), поддерживающий `-L`, `-c`, `-Lc` и форматы `%d`, `%i`, `%u`, `%a`, `%s`.
- **Откат шима:** `mount -o remount,rw / && rm -f /usr/bin/stat && sync && mount -o remount,ro /`.

### 6.2. Подтверждённые проверки на живой Станции 2 (`0.369.1.46.4793639783.20261020.295`)
- [x] **Холодная перезагрузка без `maind`:** `S99zpulsar` запускает `pulsar v0.7.0` (`armhf`), `maind` не запущен; свободны **415 МБ из 489 МБ RAM**; `S40adc` (`arecord hw:0,1`), `hardvold`, `adbd` (`:5555`) и `dropbear` (`:2222`) работают штатно.
- [x] **ALSA на холодном старте (ранее не проверено в PR #58):** `SPK mute` = `[off]`, `Master Playback Volume` = `77 [30%]` (восстановлено из `state.conf`).
- [x] **VQE и спотеры:** VQE `yandexmidi` (`1536 -> 512`, `hw:0,2` 48 kHz 16 ch), wake-спотер `alisa` (16 kHz) и командный спотер инициализируются без ошибок; earcons присутствуют в `/system/vendor/quasar/sounds/common/`.
- [x] **Железо:** LED-панель `/dev/fb0` (88 LED), `midi_touch` (`/dev/input/event1`), `gpio-keys` (`/dev/input/event0`, `hardware mute off`), датчик освещённости `LTR-308` (`iio:device0`, `50.40 lx`).
- [x] **ESPHome Native API без Home Assistant:** прямое подключение `aioesphomeapi` к `:6053` успешно — `voice_assistant_feature_flags=61` (`VOICE_ASSISTANT | SPEAKER | API_AUDIO | TIMERS | ANNOUNCE`), 23 сущности (`Media Player`, `Microphones`, `Panel`, `Follow-up duration`, `Microphone gain`, `Button`, `Hardware mic mute`, `Illuminance` и др.).
- [x] **Sendspin:** слушает `ws://192.168.x.x:8928/sendspin` (`Яндекс Станция 2`), анонсируется по mDNS.
- [x] **Сетевая активность:** `netstat -ntu` показывает **0 внешних соединений**; `auto_update=0` в `/data/pulsar/state.conf`.
- [x] **Dev-окружение на хосте:** `Python 3.11+`, `Docker`, `ffmpeg`, `opencode` (`opencode serve` готов; первоначальный Фаза-0 стенд был проверен на старом агентном рантайме, затем переведён на OpenCode + Qwen 3.8 Omni).
- [ ] **Осталось выполнить:**
  1. Добавить правило `ENGRAM-Station-Block-WAN` на OpenWrt (раздел 2 выше).
  2. Провести живой акустический тест (пункты 4–7 чек-листа): речь + Sendspin-музыка (60–80%) + ducking + barge-in + физический mute.
