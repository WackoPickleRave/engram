import React, { useCallback, useEffect, useRef, useState } from "react";
import { Button, Icon, IconButton } from "@/andeus";
import { LedBackground } from "@/components/LedBackground";
import { AppShellHeader } from "@/components/AppShellHeader";
import { isBackgroundPanelTask } from "@/components/BackgroundTasksPanel";
import { ConsoleView } from "@/components/ConsoleView";
import { TasksView } from "@/components/TasksView";
import { CalendarView } from "@/components/CalendarView";
import { MemoryView } from "@/components/MemoryView";
import {
  SystemView,
  type SystemMobileView,
  type SystemSubTab,
} from "@/components/SystemView";
import { useEngramCore } from "@/hooks/useEngramCore";
import { useIsMobile } from "@/hooks/useIsMobile";
import { apiFetch } from "@/lib/api";
import type { NavTabId } from "@/types/engram";

export function isViewportFillLayout(
  activeTab: NavTabId,
  systemSubTab: SystemSubTab,
  isMobile: boolean,
  systemMobileView: SystemMobileView
): boolean {
  return (
    activeTab === "console" ||
    (activeTab === "system" &&
      systemSubTab === "logs" &&
      (!isMobile || systemMobileView === "detail"))
  );
}

export function App() {
  const isMobile = useIsMobile();
  const prevIsMobileRef = useRef(isMobile);
  const [activeTab, setActiveTab] = useState<NavTabId>("console");
  const [consoleMobileTab, setConsoleMobileTab] = useState<"chat" | "media">("chat");
  const [systemSubTab, setSystemSubTab] = useState<SystemSubTab>("browser_cast");
  const [systemMobileView, setSystemMobileView] = useState<SystemMobileView>("menu");
  const [skillsReloadRecommended, setSkillsReloadRecommended] = useState(false);
  const [skillsDirty, setSkillsDirty] = useState(false);
  const [choiceAlert, setChoiceAlert] = useState<{
    id: string;
    question: string;
    optionsPreview: string;
  } | null>(null);
  const seenChoiceIdsRef = useRef<Set<string>>(new Set());
  const choiceInitRef = useRef(false);

  const handleUnauthorizedNav = useCallback(() => {
    setSystemSubTab("services_account");
    setSystemMobileView("detail");
    setActiveTab("system");
  }, []);

  const core = useEngramCore({ onUnauthorized: handleUnauthorizedNav });

  // Keep active System subsection open when resizing/rotating desktop -> mobile
  useEffect(() => {
    if (!prevIsMobileRef.current && isMobile && activeTab === "system") {
      setSystemMobileView("detail");
    }
    prevIsMobileRef.current = isMobile;
  }, [isMobile, activeTab]);

  // Notify when a new interactive choice arrives (from OpenCode requestUserInput or assistant [[CHOICES:...]])
  useEffect(() => {
    const candidates: Array<{ id: string; question: string; options: string[] }> = [];

    for (const u of core.userInputs) {
      if (u.status === "pending" && u.questions.length > 0) {
        const first = u.questions[0];
        candidates.push({
          id: `uinp:${u.request_id}`,
          question: first.question || "Нужен ваш выбор",
          options: first.options.map((o) => o.label),
        });
      }
    }

    const lastEntry = core.transcript[core.transcript.length - 1];
    if (
      lastEntry &&
      lastEntry.role === "assistant" &&
      lastEntry.choices &&
      lastEntry.choices.options.length > 0
    ) {
      candidates.push({
        id: `entry:${lastEntry.id}`,
        question: lastEntry.choices.question || "Ассистент предлагает выбрать вариант",
        options: lastEntry.choices.options.map((o) => o.label),
      });
    }

    // Seed initial snapshot without spamming on page load
    if (!choiceInitRef.current) {
      if (core.statusSnap || core.transcript.length > 0 || core.userInputs.length > 0) {
        for (const c of candidates) seenChoiceIdsRef.current.add(c.id);
        choiceInitRef.current = true;
      }
      return;
    }

    const fresh = candidates.find((c) => !seenChoiceIdsRef.current.has(c.id));
    if (!fresh) {
      // Clear banner if the alerted choice is no longer active
      if (choiceAlert && !candidates.some((c) => c.id === choiceAlert.id)) {
        setChoiceAlert(null);
      }
      return;
    }

    seenChoiceIdsRef.current.add(fresh.id);
    const optionsPreview = fresh.options.slice(0, 3).join(" · ");
    const isViewingChat =
      activeTab === "console" &&
      (consoleMobileTab === "chat" || window.innerWidth >= 1024);

    if (!isViewingChat) {
      setChoiceAlert({
        id: fresh.id,
        question: fresh.question,
        optionsPreview,
      });
    }

    if (
      typeof window !== "undefined" &&
      "Notification" in window &&
      window.Notification.permission === "granted" &&
      document.hidden
    ) {
      try {
        const n = new window.Notification("ENGRAM — Нужен ваш выбор", {
          body: optionsPreview
            ? `${fresh.question}\n${optionsPreview}`
            : fresh.question,
          tag: fresh.id,
        });
        n.onclick = () => {
          window.focus();
          setActiveTab("console");
          setConsoleMobileTab("chat");
          setChoiceAlert(null);
          n.close();
        };
      } catch {
        // ignore browser notification errors
      }
    }
  }, [
    core.userInputs,
    core.transcript,
    core.statusSnap,
    activeTab,
    consoleMobileTab,
    choiceAlert,
  ]);

  const openChoiceInChat = useCallback(() => {
    setActiveTab("console");
    setConsoleMobileTab("chat");
    setChoiceAlert(null);
  }, []);

  const confirmLeaveSkills = () => {
    if (
      activeTab === "system" &&
      systemSubTab === "skills" &&
      (!isMobile || systemMobileView === "detail") &&
      skillsDirty
    ) {
      if (
        !window.confirm(
          "В редакторе скиллов есть несохранённые изменения. Покинуть раздел?"
        )
      ) {
        return false;
      }
      setSkillsDirty(false);
    }
    return true;
  };

  const handleSelectTab = (next: NavTabId) => {
    if (next === activeTab) {
      if (next === "system") {
        if (systemMobileView === "detail" && !confirmLeaveSkills()) return;
        setSystemMobileView("menu");
        window.scrollTo?.(0, 0);
      }
      return;
    }
    if (!confirmLeaveSkills()) return;
    if (next === "system") {
      setSystemMobileView("menu");
    }
    setActiveTab(next);
  };

  const handleCancelTaskFromPanel = async (taskId: string) => {
    if (core.isDemoActive) return;
    await apiFetch(`/api/tasks/${encodeURIComponent(taskId)}/cancel`, {
      method: "POST",
      onUnauthorized: core.handleUnauthorized,
    });
    void core.fetchStatus({ forceActivity: true });
  };

  const activeTasksCount = core.tasks.filter(isBackgroundPanelTask).length;

  const systemNeedsAttention =
    skillsReloadRecommended ||
    core.authRequiredBanner ||
    (Boolean(core.statusSnap?.opencode) &&
      (core.statusSnap?.opencode?.authenticated === false ||
        core.statusSnap?.opencode?.connected === false) &&
      !core.isDemoActive);

  const isViewportFill = isViewportFillLayout(
    activeTab,
    systemSubTab,
    isMobile,
    systemMobileView
  );
  const hasDesktopAlert = Boolean(
    core.stale || core.activitySseDisconnectedBanner || choiceAlert
  );
  const hasAnyAlert = hasDesktopAlert || core.demoMode;

  return (
    <div
      className={`relative ${
        isViewportFill ? "viewport-fill-shell overflow-x-clip" : "min-h-dvh"
      }`}
    >
      <LedBackground
        onRendererReady={core.registerRenderer}
        onVisibilityResume={() => void core.fetchStatus()}
      />

      {/* Main Platinum Console Shell */}
      <div
        className={`relative z-10 flex flex-col ${
          isViewportFill ? "viewport-fill-shell overflow-clip" : "min-h-dvh"
        }`}
      >
        <AppShellHeader
          activeTab={activeTab}
          onSelectTab={handleSelectTab}
          stale={core.stale}
          stationConnected={Boolean(core.statusSnap?.station?.connected)}
          demoMode={core.demoMode}
          onExitDemo={core.toggleDemoMode}
          activeTasksCount={activeTasksCount}
          systemNeedsAttention={systemNeedsAttention}
          authRequiredBanner={core.authRequiredBanner}
        />

        {/* Compact Status Alert Strip (with quick Demo switch if offline) */}
        {hasAnyAlert && (
          <div
            className={`pt-safe mx-auto w-full max-w-[1360px] shrink-0 space-y-1.5 px-[var(--page-gap)] sm:px-6 ${
              hasDesktopAlert ? "md:pt-[var(--page-gap)]" : "md:hidden"
            }`}
          >
            {core.demoMode && (
              <div
                className="flex items-center justify-between gap-2 rounded-[6px] border px-2.5 py-1.5 text-xs md:hidden"
                style={{
                  background: "var(--accent-tint)",
                  borderColor: "var(--signal-orange)",
                  color: "var(--text-1)",
                }}
              >
                <span className="font-medium">Режим Demo</span>
                <Button variant="primary" size="s" onClick={core.toggleDemoMode}>
                  Выйти
                </Button>
              </div>
            )}
            {choiceAlert && (
              <div
                role="status"
                aria-live="polite"
                className="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border px-3.5 py-2 text-xs"
                style={{
                  background: "var(--accent-tint)",
                  borderColor: "var(--signal-orange)",
                  color: "var(--text-1)",
                }}
              >
                <div className="flex min-w-0 flex-1 items-center gap-2">
                  <Icon name="info-box" size={16} color="var(--signal-orange)" />
                  <div className="min-w-0">
                    <div className="truncate font-semibold text-[var(--text-1)]">
                      Нужен ваш выбор: {choiceAlert.question}
                    </div>
                    {choiceAlert.optionsPreview && (
                      <div className="truncate text-[11px] text-[var(--text-2)]">
                        {choiceAlert.optionsPreview}
                      </div>
                    )}
                  </div>
                </div>
                <div className="flex shrink-0 items-center gap-1.5">
                  <Button variant="primary" size="s" onClick={openChoiceInChat}>
                    Выбрать
                  </Button>
                  <IconButton
                    icon="close"
                    label="Скрыть уведомление"
                    variant="ghost"
                    size="s"
                    onClick={() => setChoiceAlert(null)}
                  />
                </div>
              </div>
            )}
            {core.stale && (
              <div
                role="alert"
                className="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border px-3.5 py-2 text-xs"
                style={{
                  background: "var(--negative-tint)",
                  borderColor: "var(--negative)",
                  color: "var(--negative)",
                }}
              >
                <span className="flex items-center gap-2 font-medium">
                  <Icon name="alert" size={16} />
                  Нет ответа от engram-core — показаны последние данные.
                </span>
                <div className="flex items-center gap-2">
                  {!core.demoMode && (
                    <Button variant="secondary" size="s" onClick={core.toggleDemoMode}>
                      Включить Demo
                    </Button>
                  )}
                  <Button
                    variant="secondary"
                    size="s"
                    icon="reload"
                    onClick={() => void core.fetchStatus({ forceActivity: true })}
                  >
                    Повторить
                  </Button>
                </div>
              </div>
            )}

            {core.activitySseDisconnectedBanner && !core.stale && (
              <div
                role="status"
                aria-live="polite"
                className="flex items-center gap-2 rounded-[6px] border px-3.5 py-2 text-xs"
                style={{
                  background: "var(--accent-tint)",
                  borderColor: "var(--signal-orange)",
                  color: "var(--text-1)",
                }}
              >
                <Icon name="warning-box" size={16} color="var(--signal-orange)" />
                Поток событий потерян, переподключение… (обновление через polling)
              </div>
            )}
          </div>
        )}

        {/* Active View Content (extra bottom padding on mobile for Bottom Tab Bar) */}
        <main
          className={`mx-auto w-full max-w-[1360px] flex-1 px-[var(--page-gap)] sm:px-6 ${
            hasAnyAlert
              ? "pt-[var(--page-gap)]"
              : activeTab === "system"
                ? "pt-0 md:pt-[var(--page-gap)]"
                : "pt-safe md:pt-[var(--page-gap)]"
          } ${
            isViewportFill
              ? "pb-mobile-nav flex min-h-0 flex-col overflow-clip"
              : "pb-16 md:pb-8"
          }`}
        >
          {activeTab === "console" && (
            <ConsoleView
              statusSnap={core.statusSnap}
              ledPanel={core.ledPanel}
              ledCmdStatus={core.ledCmdStatus}
              transcript={core.transcript}
              activeTurn={core.activeTurn}
              approvals={core.approvals}
              approvalsInFlight={core.approvalsInFlight}
              approvalFeedback={core.approvalFeedback}
              userInputs={core.userInputs}
              userInputsInFlight={core.userInputsInFlight}
              chatSending={core.chatSending}
              chatError={core.chatError}
              tasks={core.tasks}
              t3Watches={core.t3Watches}
              media={core.media}
              isDemoActive={core.isDemoActive}
              rendererRef={core.rendererRef}
              onSendLedPatch={core.sendLedPatch}
              onFetchLedCatalog={core.fetchLedCatalog}
              onUpdateLedEffectVars={core.updateLedEffectVars}
              onResetLedEffectVars={core.resetLedEffectVars}
              onSaveLedEffectSource={core.saveLedEffectSource}
              onDeleteLedEffect={core.deleteLedEffect}
              onOpenTasks={() => handleSelectTab("tasks")}
              onOpenAccount={() => {
                setSystemSubTab("services_account");
                setSystemMobileView("detail");
                setActiveTab("system");
              }}
              onSendMedia={(p) => void core.sendMediaControl(p)}
              onResolveApproval={(id, ok, by) => void core.resolveApproval(id, ok, by)}
              onSendChatMessage={core.sendChatMessage}
              onRespondUserInput={core.respondUserInput}
              onCancelTask={(id) => void handleCancelTaskFromPanel(id)}
              onUnauthorized={core.handleUnauthorized}
              onVoiceCompleted={() => void core.fetchStatus({ forceActivity: true })}
              activeThreadId={core.activeThreadId}
              onPrependOlderTranscript={core.prependOlderTranscript}
              onEnrichLiveTranscript={core.enrichLiveTranscript}
              onResetDialogue={core.resetDialogue}
              onInterruptDialogue={core.interruptDialogue}
              mobileTab={consoleMobileTab}
              onMobileTabChange={(tab) => {
                setConsoleMobileTab(tab);
                if (tab === "chat") setChoiceAlert(null);
              }}
            />
          )}

          {activeTab === "tasks" && (
            <TasksView
              tasks={core.tasks}
              t3Watches={core.t3Watches}
              isDemoActive={core.isDemoActive}
              onUnauthorized={core.handleUnauthorized}
              onRefresh={() => void core.fetchStatus({ forceActivity: true })}
            />
          )}

          {activeTab === "calendar" && (
            <CalendarView
              isDemoActive={core.isDemoActive}
              onUnauthorized={core.handleUnauthorized}
            />
          )}

          {activeTab === "memory" && (
            <MemoryView
              demoMode={core.demoMode}
              onUnauthorized={core.handleUnauthorized}
              pendingMemoryTurns={core.statusSnap?.dialogue?.pending_memory_turns ?? 0}
              consolidating={Boolean(core.statusSnap?.dialogue?.consolidating)}
              onRefreshStatus={() => void core.fetchStatus({ forceActivity: true })}
            />
          )}

          {activeTab === "system" && (
            <SystemView
              initialSubTab={systemSubTab}
              onSubTabChange={setSystemSubTab}
              mobileView={systemMobileView}
              onMobileViewChange={setSystemMobileView}
              hasTopAlert={hasAnyAlert}
              authRequiredBanner={core.authRequiredBanner}
              statusSnap={core.statusSnap}
              demoMode={core.demoMode}
              isDemoActive={core.isDemoActive}
              token={core.token}
              authFeedback={core.authFeedback}
              onSaveToken={core.saveToken}
              onToggleDemo={core.toggleDemoMode}
              onUnauthorized={core.handleUnauthorized}
              onRefreshStatus={() => void core.fetchStatus({ forceActivity: true })}
              skillsReloadRecommended={skillsReloadRecommended}
              onSkillsReloadRecommendedChange={setSkillsReloadRecommended}
              skillsDirty={skillsDirty}
              onSkillsDirtyChange={setSkillsDirty}
            />
          )}
        </main>
      </div>
    </div>
  );
}

export default App;
