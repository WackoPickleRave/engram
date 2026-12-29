import React from "react";
import { Badge, Button, Icon, Segmented } from "@/andeus";
import type { NavTabId } from "@/types/engram";

const NAV_ITEMS: Array<{
  id: NavTabId;
  label: string;
  icon: string;
}> = [
  { id: "console", label: "Пульт", icon: "home" },
  { id: "tasks", label: "Задачи", icon: "list" },
  { id: "calendar", label: "Календарь", icon: "calendar" },
  { id: "memory", label: "Память", icon: "grid" },
  { id: "skills", label: "Скиллы", icon: "file" },
  { id: "system", label: "Система", icon: "sliders" },
];

export function AppShellHeader({
  activeTab,
  onSelectTab,
  stale,
  stationConnected,
  demoMode,
  onExitDemo,
  activeTasksCount,
  skillsReloadRecommended,
  systemNeedsAttention,
  authRequiredBanner,
}: {
  activeTab: NavTabId;
  onSelectTab: (tab: NavTabId) => void;
  stale: boolean;
  stationConnected: boolean;
  demoMode: boolean;
  onExitDemo: () => void;
  activeTasksCount: number;
  skillsReloadRecommended: boolean;
  systemNeedsAttention: boolean;
  authRequiredBanner: boolean;
}) {
  const connTone = stale ? "negative" : stationConnected ? "positive" : "accent";
  const connLabel = stale
    ? "Нет API"
    : stationConnected
      ? "В сети"
      : "Ожидание";

  return (
    <>
      {/* Top Platinum Instrument Bar (Desktop only; mobile uses bottom nav exclusively) */}
      <header
        className="sticky top-0 z-30 hidden shrink-0 border-b md:block"
        style={{
          background: "var(--surface-panel)",
          borderColor: "var(--border-1)",
          boxShadow: "0 1px 0 rgba(255,255,255,0.65)",
        }}
      >
        <div className="mx-auto grid max-w-[1360px] grid-cols-[1fr_auto_1fr] items-center gap-3 px-4 py-2.5 sm:px-6">
          {/* Left: Brand & Hardware LED Status */}
          <div className="flex items-center gap-3 justify-self-start">
            <button
              type="button"
              onClick={() => onSelectTab("console")}
              className="flex cursor-pointer items-center gap-2 text-left"
            >
              <span
                className="flex h-7 w-7 items-center justify-center rounded-[5px] text-white"
                style={{
                  background: "var(--platinum-900)",
                  boxShadow: "var(--shadow-control)",
                }}
              >
                <span
                  className="h-2.5 w-2.5 rounded-full"
                  style={{ background: "var(--signal-orange)" }}
                />
              </span>
              <span className="text-sm font-bold tracking-[0.14em] text-[var(--text-1)]">
                ENGRAM
              </span>
            </button>

            <Badge tone={connTone} led>
              {connLabel}
            </Badge>
          </div>

          {/* Center: Desktop 6-section Hardware Segmented Nav */}
          <nav aria-label="Разделы пульта" className="hidden justify-self-center md:block">
            <Segmented
              value={activeTab}
              onChange={(val) => onSelectTab(val as NavTabId)}
              options={NAV_ITEMS.map((item) => {
                const showTasksBadge = item.id === "tasks" && activeTasksCount > 0;
                const showWarnDot =
                  (item.id === "skills" && skillsReloadRecommended) ||
                  (item.id === "system" && systemNeedsAttention);

                return {
                  value: item.id,
                  label: (
                    <span className="inline-flex items-center gap-1.5">
                      <span>{item.label}</span>
                      {showTasksBadge && (
                        <span
                          className="tabular inline-flex h-4 min-w-4 items-center justify-center rounded-full px-1 text-[10px] font-bold text-white"
                          style={{ background: "var(--signal-orange)" }}
                        >
                          {activeTasksCount}
                        </span>
                      )}
                      {showWarnDot && (
                        <span
                          className="h-2 w-2 rounded-full"
                          style={{ background: "var(--signal-orange)" }}
                          aria-hidden="true"
                        />
                      )}
                    </span>
                  ),
                };
              })}
            />
          </nav>

          {/* Right: Quick Actions */}
          <div className="flex items-center justify-end gap-2 justify-self-end">
            {demoMode && (
              <Button variant="primary" size="s" onClick={onExitDemo}>
                Выйти из Demo
              </Button>
            )}
            {authRequiredBanner && (
              <Button
                variant="primary"
                size="s"
                icon="lock"
                onClick={() => onSelectTab("system")}
              >
                <span>Токен</span>
              </Button>
            )}
          </div>
        </div>
      </header>

      {/* Mobile Bottom Navigation Bar (Compact thumb-zone with safe-area) */}
      <nav
        aria-label="Мобильная навигация"
        className="pb-safe fixed inset-x-0 bottom-0 z-40 border-t md:hidden"
        style={{
          background: "var(--surface-panel)",
          borderColor: "var(--border-1)",
          boxShadow: "0 -2px 10px rgba(27,26,24,0.10)",
        }}
      >
        <div className="grid grid-cols-6 px-1 pt-1">
          {NAV_ITEMS.map((item) => {
            const active = activeTab === item.id;
            const showTasksBadge = item.id === "tasks" && activeTasksCount > 0;
            const showWarnDot =
              (item.id === "skills" && skillsReloadRecommended) ||
              (item.id === "system" && systemNeedsAttention);

            return (
              <button
                key={item.id}
                type="button"
                onClick={() => onSelectTab(item.id)}
                className="relative flex min-h-[40px] min-w-0 cursor-pointer flex-col items-center justify-center gap-0.5 rounded-[5px] px-1 py-0.5 transition-colors"
                style={{
                  color: active ? "var(--signal-orange)" : "var(--text-3)",
                  background: active ? "var(--surface-raised)" : "transparent",
                  boxShadow: active ? "var(--shadow-control)" : "none",
                }}
              >
                <span className="relative">
                  <Icon name={item.icon} size={16} />
                  {showTasksBadge && (
                    <span
                      className="tabular absolute -top-1.5 -right-2.5 flex h-3.5 min-w-3.5 items-center justify-center rounded-full px-1 text-[9px] font-bold text-white"
                      style={{ background: "var(--signal-orange)" }}
                    >
                      {activeTasksCount}
                    </span>
                  )}
                  {showWarnDot && (
                    <span
                      className="absolute -top-0.5 -right-1 h-1.5 w-1.5 rounded-full"
                      style={{ background: "var(--signal-orange)" }}
                    />
                  )}
                </span>
                <span className="max-w-full truncate text-[10px] leading-tight font-semibold tracking-wide">
                  {item.label}
                </span>
              </button>
            );
          })}
        </div>
      </nav>
    </>
  );
}
