/* ENGRAM Obsidian Memory Graph — Offline Canvas 2D Force-Directed Renderer */
(function (global) {
  "use strict";

  const GROUP_META = {
    topic: { label: "Темы", color: "#3b82f6", glow: "rgba(59, 130, 246, 0.40)" },
    episode: { label: "Беседы", color: "#10b981", glow: "rgba(16, 185, 129, 0.36)" },
    memory: { label: "Факты", color: "#38bdf8", glow: "rgba(56, 189, 248, 0.35)" },
    profile: { label: "Профиль", color: "#f59e0b", glow: "rgba(245, 158, 11, 0.38)" },
    note: { label: "Заметки", color: "#34d399", glow: "rgba(52, 211, 153, 0.32)" },
    history: { label: "История", color: "#a78bfa", glow: "rgba(167, 139, 250, 0.32)" },
    unresolved: { label: "Ссылки (нет файла)", color: "#64748b", glow: "rgba(100, 116, 139, 0.25)" },
    tag: { label: "Тег", color: "#f472b6", glow: "rgba(244, 114, 182, 0.28)" },
  };

  function clamp(v, min, max) {
    return Math.max(min, Math.min(max, v));
  }

  class EngramMemoryGraph {
    constructor(canvas, options) {
      this.canvas = canvas;
      this.ctx = canvas.getContext("2d");
      this.opts = Object.assign(
        {
          onSelectNode: null,
          onHoverNode: null,
        },
        options || {}
      );

      this.rawGraph = { nodes: [], edges: [], stats: {} };
      this.nodes = [];
      this.edges = [];
      this.nodeById = new Map();
      this.adjacency = new Map();

      this.visibleGroups = new Set([
        "topic",
        "episode",
        "memory",
        "profile",
        "note",
        "history",
        "unresolved",
      ]);
      this.showTagsAsNodes = false;
      this.searchQuery = "";

      this.hoveredId = null;
      this.selectedId = null;
      this.dragNode = null;
      this.dragMoved = false;
      this.panning = false;
      this.panStart = { x: 0, y: 0 };
      this.cam = { x: 0, y: 0, zoom: 1 };

      this.alpha = 0;
      this.rafId = null;
      this.paused = true;
      this.dpr = 1;
      this.width = 600;
      this.height = 420;

      this._bindEvents();
      this.resize();
    }

    _bindEvents() {
      const c = this.canvas;
      c.addEventListener("pointerdown", (e) => this._onPointerDown(e));
      window.addEventListener("pointermove", (e) => this._onPointerMove(e));
      window.addEventListener("pointerup", (e) => this._onPointerUp(e));
      c.addEventListener("wheel", (e) => this._onWheel(e), { passive: false });
      c.addEventListener("mouseleave", () => {
        if (this.hoveredId !== null) {
          this.hoveredId = null;
          this._notifyHover(null);
          this._requestDraw();
        }
      });

      if (typeof ResizeObserver !== "undefined") {
        this._ro = new ResizeObserver((entries) => {
          const entry = entries && entries.length ? entries[0] : null;
          this.resize(entry);
        });
        if (c.parentElement) this._ro.observe(c.parentElement);
      }
    }

    resize(entry) {
      const parent = this.canvas.parentElement;
      let rawW = 0;
      let rawH = 0;
      if (entry && entry.contentRect) {
        rawW = entry.contentRect.width;
        rawH = entry.contentRect.height;
      } else if (parent) {
        rawW = parent.clientWidth;
        rawH = parent.clientHeight;
      } else {
        const rect = this.canvas.getBoundingClientRect();
        rawW = rect.width;
        rawH = rect.height;
      }

      if (!Number.isFinite(rawW) || !Number.isFinite(rawH) || rawW <= 0 || rawH <= 0) {
        return;
      }

      const w = clamp(Math.floor(rawW), 240, 4096);
      const h = clamp(Math.floor(rawH), 240, 4096);
      const dpr = clamp(global.devicePixelRatio || 1, 1, 2);
      const pixelW = clamp(Math.floor(w * dpr), 1, 8192);
      const pixelH = clamp(Math.floor(h * dpr), 1, 8192);

      if (
        this.width === w &&
        this.height === h &&
        this.dpr === dpr &&
        this.canvas.width === pixelW &&
        this.canvas.height === pixelH
      ) {
        return;
      }

      this.dpr = dpr;
      this.width = w;
      this.height = h;
      this.canvas.width = pixelW;
      this.canvas.height = pixelH;
      this.canvas.style.width = `${w}px`;
      this.canvas.style.height = `${h}px`;
      this._requestDraw();
    }

    setData(graphPayload, autoTagsHint) {
      this.rawGraph = graphPayload || { nodes: [], edges: [], stats: {} };
      if (typeof autoTagsHint === "boolean") {
        this.showTagsAsNodes = autoTagsHint;
      }
      this._rebuildSimulationGraph(true);
    }

    setVisibleGroup(group, visible) {
      if (visible) this.visibleGroups.add(group);
      else this.visibleGroups.delete(group);
      this._rebuildSimulationGraph(false);
    }

    setShowTagsAsNodes(enabled) {
      this.showTagsAsNodes = Boolean(enabled);
      this._rebuildSimulationGraph(true);
    }

    setSearchQuery(query) {
      this.searchQuery = String(query ?? "").trim().toLowerCase();
      this._requestDraw();
    }

    selectNodeById(id) {
      this.selectedId = id || null;
      const node = id ? this.nodeById.get(id) : null;
      if (node && this.opts.onSelectNode) {
        this.opts.onSelectNode(node, this.getNeighbors(id));
      }
      this._requestDraw();
    }

    zoomBy(factor) {
      this.cam.zoom = clamp(this.cam.zoom * factor, 0.25, 3.5);
      this._requestDraw();
    }

    resetView() {
      this.cam = { x: 0, y: 0, zoom: 1 };
      this._requestDraw();
    }

    pause() {
      this.paused = true;
      if (this.rafId !== null) {
        cancelAnimationFrame(this.rafId);
        this.rafId = null;
      }
    }

    resume() {
      this.paused = false;
      this.resize();
      if (this.alpha > 0.008) {
        this._ensureLoop();
      } else {
        this._requestDraw();
      }
    }

    getNeighbors(id) {
      const adj = this.adjacency.get(id);
      if (!adj) return [];
      const out = [];
      for (const nid of adj) {
        const n = this.nodeById.get(nid);
        if (n) out.push(n);
      }
      return out;
    }

    _rebuildSimulationGraph(reheat) {
      const prevPos = new Map();
      for (const n of this.nodes) {
        prevPos.set(n.id, { x: n.x, y: n.y, vx: n.vx, vy: n.vy });
      }

      const rawNodes = Array.isArray(this.rawGraph.nodes) ? this.rawGraph.nodes : [];
      const rawEdges = Array.isArray(this.rawGraph.edges) ? this.rawGraph.edges : [];

      const activeNodes = [];
      const activeIds = new Set();

      for (const rn of rawNodes) {
        if (!this.visibleGroups.has(rn.group)) continue;
        activeIds.add(rn.id);
        const prev = prevPos.get(rn.id);
        activeNodes.push(
          Object.assign({}, rn, {
            x: prev ? prev.x : 0,
            y: prev ? prev.y : 0,
            vx: prev ? prev.vx : 0,
            vy: prev ? prev.vy : 0,
            isTagNode: false,
          })
        );
      }

      const activeEdges = [];
      for (const re of rawEdges) {
        if (activeIds.has(re.source) && activeIds.has(re.target)) {
          activeEdges.push({
            source: re.source,
            target: re.target,
            kind: re.kind || "weighted",
            weight: typeof re.weight === "number" ? clamp(re.weight, 0.05, 1.0) : 0.75,
            relation: re.relation || "",
          });
        }
      }

      if (this.showTagsAsNodes) {
        const tagMap = new Map();
        for (const n of activeNodes) {
          if (n.unresolved || !Array.isArray(n.tags)) continue;
          for (const tag of n.tags) {
            const tagId = `tag:${tag}`;
            if (!tagMap.has(tagId)) {
              const prev = prevPos.get(tagId);
              tagMap.set(tagId, {
                id: tagId,
                path: "",
                title: `#${tag}`,
                group: "tag",
                tags: [tag],
                updated_at: null,
                size_bytes: 0,
                unresolved: false,
                degree: 0,
                isTagNode: true,
                x: prev ? prev.x : 0,
                y: prev ? prev.y : 0,
                vx: prev ? prev.vx : 0,
                vy: prev ? prev.vy : 0,
              });
            }
            const tagNode = tagMap.get(tagId);
            tagNode.degree += 1;
            activeEdges.push({
              source: n.id,
              target: tagId,
              kind: "tag",
              weight: 0.45,
              relation: "тег",
            });
          }
        }
        for (const tn of tagMap.values()) {
          activeNodes.push(tn);
        }
      }

      // Deterministic initial circle placement for new nodes
      const count = activeNodes.length;
      const radius = Math.max(70, Math.min(220, count * 16));
      activeNodes.forEach((n, idx) => {
        if (!prevPos.has(n.id)) {
          if (count === 1) {
            n.x = 0;
            n.y = 0;
          } else {
            const angle = (idx / count) * Math.PI * 2;
            const jitter = ((idx % 3) - 1) * 14;
            n.x = Math.cos(angle) * (radius + jitter);
            n.y = Math.sin(angle) * (radius + jitter);
          }
        }
      });

      this.nodes = activeNodes;
      this.edges = activeEdges;
      this.nodeById = new Map(activeNodes.map((n) => [n.id, n]));
      this.adjacency = new Map();
      for (const n of activeNodes) {
        this.adjacency.set(n.id, new Set());
      }
      for (const e of activeEdges) {
        if (this.adjacency.has(e.source)) this.adjacency.get(e.source).add(e.target);
        if (this.adjacency.has(e.target)) this.adjacency.get(e.target).add(e.source);
      }

      if (reheat || prevPos.size === 0) {
        this.alpha = activeNodes.length > 1 ? 0.9 : 0.15;
      } else {
        this.alpha = Math.max(this.alpha, 0.25);
      }

      if (!this.paused) {
        this._ensureLoop();
      }
    }

    _ensureLoop() {
      if (this.paused || this.rafId !== null) return;
      const tick = () => {
        this.rafId = null;
        if (this.paused) return;

        const running = this._stepPhysics();
        this._draw();

        if (running || this.dragNode) {
          this.rafId = requestAnimationFrame(tick);
        }
      };
      this.rafId = requestAnimationFrame(tick);
    }

    _requestDraw() {
      if (this.paused) return;
      if (this.rafId === null) {
        this.rafId = requestAnimationFrame(() => {
          this.rafId = null;
          if (!this.paused) this._draw();
        });
      }
    }

    _stepPhysics() {
      const nodes = this.nodes;
      const nCount = nodes.length;
      if (nCount === 0 || this.alpha < 0.008) {
        this.alpha = 0;
        return false;
      }

      const repulse = 2600;
      const centerPull = 0.022;
      const damping = 0.82;

      // Pairwise repulsion (fast enough for <= 2000 nodes; cap if huge)
      for (let i = 0; i < nCount; i++) {
        const a = nodes[i];
        // Centering force
        a.vx -= a.x * centerPull * this.alpha;
        a.vy -= a.y * centerPull * this.alpha;

        for (let j = i + 1; j < nCount; j++) {
          const b = nodes[j];
          let dx = b.x - a.x;
          let dy = b.y - a.y;
          let distSq = dx * dx + dy * dy;
          if (distSq < 1) {
            dx = (i % 2 === 0 ? 1 : -1) * 0.5;
            dy = (j % 2 === 0 ? 1 : -1) * 0.5;
            distSq = 1;
          }
          if (distSq > 260 * 260) continue;
          const dist = Math.sqrt(distSq);
          const force = (repulse / distSq) * this.alpha;
          const fx = (dx / dist) * force;
          const fy = (dy / dist) * force;
          a.vx -= fx;
          a.vy -= fy;
          b.vx += fx;
          b.vy += fy;
        }
      }

      // Edge spring attraction scaled by GPT edge weight
      for (const e of this.edges) {
        const s = this.nodeById.get(e.source);
        const t = this.nodeById.get(e.target);
        if (!s || !t) continue;
        const dx = t.x - s.x;
        const dy = t.y - s.y;
        const dist = Math.sqrt(dx * dx + dy * dy) || 1;
        const w = clamp(Number(e.weight) || 0.75, 0.1, 1.0);
        const targetDist =
          e.kind === "tag"
            ? 88
            : e.kind === "semantic"
              ? 136
              : Math.round(138 - w * 44);
        const stiffness =
          e.kind === "tag" ? 0.045 : e.kind === "semantic" ? 0.032 + w * 0.03 : 0.038 + w * 0.065;
        const diff = (dist - targetDist) * stiffness * this.alpha;
        const fx = (dx / dist) * diff;
        const fy = (dy / dist) * diff;
        s.vx += fx;
        s.vy += fy;
        t.vx -= fx;
        t.vy -= fy;
      }

      for (const n of nodes) {
        if (this.dragNode && this.dragNode.id === n.id) {
          n.vx = 0;
          n.vy = 0;
          continue;
        }
        n.vx *= damping;
        n.vy *= damping;
        n.x += clamp(n.vx, -18, 18);
        n.y += clamp(n.vy, -18, 18);
      }

      this.alpha *= 0.982;
      return this.alpha >= 0.008;
    }

    _screenToWorld(sx, sy) {
      return {
        x: (sx - this.width / 2 - this.cam.x) / this.cam.zoom,
        y: (sy - this.height / 2 - this.cam.y) / this.cam.zoom,
      };
    }

    _nodeRadius(n) {
      if (n.isTagNode) return 5.5;
      if (n.group === "profile") return 12;
      const imp = clamp(typeof n.importance === "number" ? n.importance : 0.65, 0.1, 1.0);
      const degBoost = Math.sqrt(n.degree || 0) * 1.45;
      if (n.superseded) return clamp(5.0 + degBoost * 0.5, 5.0, 8.5);
      if (n.group === "topic") return clamp(8.0 + imp * 5.0 + degBoost, 8.5, 18.0);
      return clamp(5.8 + imp * 3.8 + degBoost, 6.2, 15.0);
    }

    _hitTest(sx, sy) {
      const w = this._screenToWorld(sx, sy);
      const hitPad = 6 / this.cam.zoom;
      for (let i = this.nodes.length - 1; i >= 0; i--) {
        const n = this.nodes[i];
        const r = this._nodeRadius(n) + hitPad;
        const dx = w.x - n.x;
        const dy = w.y - n.y;
        if (dx * dx + dy * dy <= r * r) {
          return n;
        }
      }
      return null;
    }

    _canvasCoords(e) {
      const rect = this.canvas.getBoundingClientRect();
      return {
        x: e.clientX - rect.left,
        y: e.clientY - rect.top,
      };
    }

    _notifyHover(node) {
      if (this.opts.onHoverNode) {
        this.opts.onHoverNode(node);
      }
    }

    _onPointerDown(e) {
      if (e.button !== 0) return;
      const pt = this._canvasCoords(e);
      const hit = this._hitTest(pt.x, pt.y);
      this.dragMoved = false;
      if (hit) {
        this.dragNode = hit;
        this.canvas.style.cursor = "grabbing";
      } else {
        this.panning = true;
        this.panStart = { x: pt.x - this.cam.x, y: pt.y - this.cam.y };
        this.canvas.style.cursor = "grabbing";
      }
    }

    _onPointerMove(e) {
      const pt = this._canvasCoords(e);
      if (this.dragNode) {
        this.dragMoved = true;
        const w = this._screenToWorld(pt.x, pt.y);
        this.dragNode.x = w.x;
        this.dragNode.y = w.y;
        this.alpha = Math.max(this.alpha, 0.22);
        this._ensureLoop();
        return;
      }
      if (this.panning) {
        this.dragMoved = true;
        this.cam.x = pt.x - this.panStart.x;
        this.cam.y = pt.y - this.panStart.y;
        this._requestDraw();
        return;
      }

      const rect = this.canvas.getBoundingClientRect();
      if (
        e.clientX < rect.left ||
        e.clientX > rect.right ||
        e.clientY < rect.top ||
        e.clientY > rect.bottom
      ) {
        return;
      }

      const hit = this._hitTest(pt.x, pt.y);
      const nextId = hit ? hit.id : null;
      this.canvas.style.cursor = hit ? "pointer" : "grab";
      if (nextId !== this.hoveredId) {
        this.hoveredId = nextId;
        this._notifyHover(hit);
        this._requestDraw();
      }
    }

    _onPointerUp(e) {
      if (this.dragNode) {
        const clickedNode = !this.dragMoved ? this.dragNode : null;
        this.dragNode = null;
        this.canvas.style.cursor = "pointer";
        if (clickedNode) {
          this.selectNodeById(clickedNode.id);
        }
        return;
      }
      if (this.panning) {
        const wasClick = !this.dragMoved;
        this.panning = false;
        this.canvas.style.cursor = "grab";
        if (wasClick) {
          const pt = this._canvasCoords(e);
          const hit = this._hitTest(pt.x, pt.y);
          if (!hit && this.selectedId) {
            this.selectedId = null;
            if (this.opts.onSelectNode) this.opts.onSelectNode(null, []);
            this._requestDraw();
          }
        }
      }
    }

    _onWheel(e) {
      e.preventDefault();
      const pt = this._canvasCoords(e);
      const before = this._screenToWorld(pt.x, pt.y);
      const factor = e.deltaY < 0 ? 1.12 : 0.89;
      this.cam.zoom = clamp(this.cam.zoom * factor, 0.25, 3.5);
      this.cam.x = pt.x - this.width / 2 - before.x * this.cam.zoom;
      this.cam.y = pt.y - this.height / 2 - before.y * this.cam.zoom;
      this._requestDraw();
    }

    _matchesSearch(node) {
      if (!this.searchQuery) return true;
      const q = this.searchQuery;
      if ((node.title || "").toLowerCase().includes(q)) return true;
      if ((node.label || "").toLowerCase().includes(q)) return true;
      if ((node.summary || "").toLowerCase().includes(q)) return true;
      if ((node.path || "").toLowerCase().includes(q)) return true;
      if (Array.isArray(node.tags)) {
        return node.tags.some((t) => {
          const normalized = String(t).replace(/^#/, "").toLowerCase();
          return normalized.includes(q) || `#${normalized}`.includes(q);
        });
      }
      return false;
    }

    _draw() {
      const ctx = this.ctx;
      const w = this.width;
      const h = this.height;
      ctx.save();
      ctx.scale(this.dpr, this.dpr);
      ctx.clearRect(0, 0, w, h);

      // Subtle radial grid backdrop
      const bgGrad = ctx.createRadialGradient(w * 0.5, h * 0.45, 20, w * 0.5, h * 0.5, Math.max(w, h) * 0.7);
      bgGrad.addColorStop(0, "rgba(22, 28, 44, 0.52)");
      bgGrad.addColorStop(1, "rgba(7, 10, 18, 0.86)");
      ctx.fillStyle = bgGrad;
      ctx.fillRect(0, 0, w, h);

      if (this.nodes.length === 0) {
        ctx.fillStyle = "rgba(226, 232, 240, 0.65)";
        ctx.font = "14px -apple-system, BlinkMacSystemFont, sans-serif";
        ctx.textAlign = "center";
        ctx.fillText("Нет заметок для отображения с текущими фильтрами", w / 2, h / 2);
        ctx.restore();
        return;
      }

      ctx.translate(w / 2 + this.cam.x, h / 2 + this.cam.y);
      ctx.scale(this.cam.zoom, this.cam.zoom);

      const focusId = this.hoveredId || this.selectedId;
      const focusAdj = focusId ? this.adjacency.get(focusId) : null;
      const hasSearch = Boolean(this.searchQuery);

      // Draw weighted edges
      const incidentEdgeLabels = [];
      for (const e of this.edges) {
        const s = this.nodeById.get(e.source);
        const t = this.nodeById.get(e.target);
        if (!s || !t) continue;

        const ew = clamp(Number(e.weight) || 0.75, 0.1, 1.0);
        const isIncident = focusId && (e.source === focusId || e.target === focusId);
        const searchMatch =
          !hasSearch || (this._matchesSearch(s) && this._matchesSearch(t));

        ctx.beginPath();
        ctx.moveTo(s.x, s.y);
        ctx.lineTo(t.x, t.y);
        if (e.kind === "tag") {
          ctx.setLineDash([3, 4]);
        } else if (e.kind === "semantic" || e.kind === "supersedes") {
          ctx.setLineDash([4, 4]);
        } else {
          ctx.setLineDash([]);
        }

        if (isIncident) {
          ctx.strokeStyle =
            e.kind === "tag"
              ? "rgba(244, 114, 182, 0.75)"
              : e.kind === "semantic"
                ? `rgba(56, 189, 248, ${(0.45 + ew * 0.45).toFixed(2)})`
                : `rgba(147, 197, 253, ${(0.55 + ew * 0.42).toFixed(2)})`;
          ctx.lineWidth = (0.9 + ew * 2.2) / Math.sqrt(this.cam.zoom);
          if (e.kind !== "tag" && e.relation) {
            incidentEdgeLabels.push({
              x: (s.x + t.x) * 0.5,
              y: (s.y + t.y) * 0.5,
              text: `${e.relation} · ${ew.toFixed(2)}`,
            });
          }
        } else if (focusId || !searchMatch) {
          ctx.strokeStyle = "rgba(148, 163, 184, 0.08)";
          ctx.lineWidth = 0.8 / Math.sqrt(this.cam.zoom);
        } else {
          ctx.strokeStyle =
            e.kind === "tag"
              ? "rgba(244, 114, 182, 0.20)"
              : e.kind === "semantic"
                ? `rgba(56, 189, 248, ${(0.12 + ew * 0.22).toFixed(2)})`
                : `rgba(148, 163, 184, ${(0.14 + ew * 0.34).toFixed(2)})`;
          ctx.lineWidth = (0.65 + ew * 1.45) / Math.sqrt(this.cam.zoom);
        }
        ctx.stroke();
      }
      ctx.setLineDash([]);

      // Draw relation labels on incident edges when hovering/selecting a node
      if (incidentEdgeLabels.length > 0 && incidentEdgeLabels.length <= 10) {
        ctx.save();
        ctx.font = `${Math.round(10.5 / Math.sqrt(this.cam.zoom))}px -apple-system, BlinkMacSystemFont, sans-serif`;
        ctx.textAlign = "center";
        ctx.textBaseline = "middle";
        for (const lbl of incidentEdgeLabels) {
          const shortRel = lbl.text.length > 32 ? `${lbl.text.slice(0, 31)}…` : lbl.text;
          ctx.fillStyle = "rgba(15, 23, 42, 0.82)";
          const tw = ctx.measureText(shortRel).width + 8;
          ctx.fillRect(lbl.x - tw / 2, lbl.y - 7, tw, 14);
          ctx.fillStyle = "rgba(191, 219, 254, 0.95)";
          ctx.fillText(shortRel, lbl.x, lbl.y);
        }
        ctx.restore();
      }

      // Draw nodes
      const showAllLabels = this.nodes.length <= 24 || this.cam.zoom >= 1.15;
      ctx.font = "12px -apple-system, BlinkMacSystemFont, sans-serif";
      ctx.textAlign = "center";
      ctx.textBaseline = "top";

      for (const n of this.nodes) {
        const meta = GROUP_META[n.group] || GROUP_META.note;
        const r = this._nodeRadius(n);
        const isFocus = focusId === n.id;
        const isNeighbor = focusAdj ? focusAdj.has(n.id) : false;
        const isSelected = this.selectedId === n.id;
        const matchesSearch = this._matchesSearch(n);

        let alpha = 1.0;
        if (focusId && !isFocus && !isNeighbor) alpha = 0.22;
        if (hasSearch && !matchesSearch && !isFocus) alpha = Math.min(alpha, 0.2);

        ctx.save();
        ctx.globalAlpha = alpha;

        if (isFocus || isSelected || n.group === "profile") {
          ctx.beginPath();
          ctx.arc(n.x, n.y, r + 5, 0, Math.PI * 2);
          ctx.fillStyle = meta.glow;
          ctx.fill();
        }

        ctx.beginPath();
        ctx.arc(n.x, n.y, r, 0, Math.PI * 2);
        if (n.unresolved || n.superseded) {
          ctx.fillStyle = "rgba(15, 23, 42, 0.85)";
          ctx.fill();
          ctx.setLineDash([2.5, 2.5]);
          ctx.strokeStyle = meta.color;
          ctx.lineWidth = 1.5;
          ctx.stroke();
          ctx.setLineDash([]);
        } else {
          ctx.fillStyle = meta.color;
          ctx.fill();
          if (isSelected || isFocus) {
            ctx.strokeStyle = "#ffffff";
            ctx.lineWidth = 1.8;
            ctx.stroke();
          }
        }

        const shouldLabel =
          isFocus || isSelected || isNeighbor || (hasSearch && matchesSearch) || showAllLabels;
        if (shouldLabel) {
          const label = n.title || n.id;
          const shortLabel = label.length > 26 ? `${label.slice(0, 25)}…` : label;
          ctx.fillStyle = isFocus || isSelected ? "#ffffff" : "rgba(226, 232, 240, 0.88)";
          ctx.fillText(shortLabel, n.x, n.y + r + 4);
        }

        ctx.restore();
      }

      ctx.restore();
    }
  }

  function escapeHtml(str) {
    return String(str || "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function formatInlineMarkdown(escapedLine) {
    // Inline code `...`
    let out = escapedLine.replace(/`([^`]+)`/g, "<code>$1</code>");
    // Bold **...**
    out = out.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
    // Italic *...*
    out = out.replace(/(^|[^*])\*([^*]+)\*/g, "$1<em>$2</em>");
    // Wikilinks [[Target|Alias]] or [[Target]]
    out = out.replace(/(!?)\[\[([^\]]+)\]\]/g, (_, bang, inner) => {
      if (bang === "!") return `<span class="md-embed">[вложение: ${inner}]</span>`;
      const parts = inner.split("|");
      const targetRaw = (parts[0] || "").split("#")[0].trim();
      const label = (parts[1] || parts[0] || "").trim();
      return `<button type="button" class="md-wikilink" data-wikilink="${targetRaw}">${label}</button>`;
    });
    // Inline tags #tag
    out = out.replace(/(^|\s)#([A-Za-zА-Яа-яЁё0-9_][A-Za-zА-Яа-яЁё0-9_/\-]*)/g, '$1<span class="md-tag">#$2</span>');
    return out;
  }

  function renderMarkdownPreview(rawMarkdown) {
    let text = String(rawMarkdown || "").replace(/\r\n/g, "\n");
    // Strip YAML frontmatter for clean reading
    if (text.startsWith("---\n")) {
      const endIdx = text.indexOf("\n---\n", 4);
      if (endIdx !== -1) {
        text = text.slice(endIdx + 5);
      } else if (text.endsWith("\n---")) {
        text = "";
      }
    }

    const lines = text.split("\n");
    const html = [];
    let inCode = false;
    let codeBuf = [];
    let inList = false;

    const closeList = () => {
      if (inList) {
        html.push("</ul>");
        inList = false;
      }
    };

    for (const line of lines) {
      const trimmed = line.trim();
      if (trimmed.startsWith("```") || trimmed.startsWith("~~~")) {
        closeList();
        if (!inCode) {
          inCode = true;
          codeBuf = [];
        } else {
          html.push(`<pre class="md-pre"><code>${escapeHtml(codeBuf.join("\n"))}</code></pre>`);
          inCode = false;
          codeBuf = [];
        }
        continue;
      }
      if (inCode) {
        codeBuf.push(line);
        continue;
      }

      if (!trimmed) {
        closeList();
        continue;
      }

      if (trimmed.startsWith("### ")) {
        closeList();
        html.push(`<h4>${formatInlineMarkdown(escapeHtml(trimmed.slice(4)))}</h4>`);
      } else if (trimmed.startsWith("## ")) {
        closeList();
        html.push(`<h3>${formatInlineMarkdown(escapeHtml(trimmed.slice(3)))}</h3>`);
      } else if (trimmed.startsWith("# ")) {
        closeList();
        html.push(`<h2>${formatInlineMarkdown(escapeHtml(trimmed.slice(2)))}</h2>`);
      } else if (trimmed.startsWith("- ") || trimmed.startsWith("* ")) {
        if (!inList) {
          html.push("<ul>");
          inList = true;
        }
        html.push(`<li>${formatInlineMarkdown(escapeHtml(trimmed.slice(2)))}</li>`);
      } else if (trimmed.startsWith("> ")) {
        closeList();
        html.push(`<blockquote>${formatInlineMarkdown(escapeHtml(trimmed.slice(2)))}</blockquote>`);
      } else if (trimmed === ">") {
        closeList();
      } else {
        closeList();
        html.push(`<p>${formatInlineMarkdown(escapeHtml(line))}</p>`);
      }
    }

    if (inCode && codeBuf.length > 0) {
      html.push(`<pre class="md-pre"><code>${escapeHtml(codeBuf.join("\n"))}</code></pre>`);
    }
    closeList();

    return html.join("\n");
  }

  global.EngramMemoryGraph = EngramMemoryGraph;
  global.renderEngramMarkdown = renderMarkdownPreview;
  global.ENGRAM_MEMORY_GROUPS = GROUP_META;
})(window);
