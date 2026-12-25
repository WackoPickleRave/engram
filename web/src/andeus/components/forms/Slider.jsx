import React from 'react';

const { useRef, useState } = React;
/** Fader: recessed slot + raised cap with an orange index line. */
function Slider({
  value,
  defaultValue = 0.5,
  min = 0,
  max = 1,
  step = 0,
  onChange,
  onCommit,
  disabled = false,
  label,
  format,
  width = 200,
  style,
}) {
  const [inner, setInner] = useState(defaultValue);
  const v = value ?? inner;
  const ref = useRef(null);
  const pct = (v - min) / (max - min);
  const compute = (clientX) => {
    if (!ref.current) return v;
    const r = ref.current.getBoundingClientRect();
    if (r.width <= 0) return v;
    let n = min + Math.min(1, Math.max(0, (clientX - r.left) / r.width)) * (max - min);
    if (step) n = Math.round(n / step) * step;
    return Math.min(max, Math.max(min, n));
  };
  const set = (clientX) => {
    const n = compute(clientX);
    if (value === undefined) setInner(n);
    onChange && onChange(n);
    return n;
  };
  const down = (e) => {
    if (disabled) return;
    e.preventDefault?.();
    const target = e.currentTarget;
    const pointerId = e.pointerId;
    if (pointerId !== undefined) {
      try {
        target?.setPointerCapture?.(pointerId);
      } catch {
        // Synthetic events or detached nodes may reject pointer capture.
      }
    }
    let last = set(e.clientX);
    let committed = false;
    const mv = (ev) => {
      last = set(ev.clientX);
    };
    const up = () => {
      if (committed) return;
      committed = true;
      if (pointerId !== undefined) {
        try {
          target?.releasePointerCapture?.(pointerId);
        } catch {
          // ignore
        }
      }
      window.removeEventListener('pointermove', mv);
      window.removeEventListener('pointerup', up);
      window.removeEventListener('pointercancel', up);
      onCommit && onCommit(last);
    };
    window.addEventListener('pointermove', mv);
    window.addEventListener('pointerup', up);
    window.addEventListener('pointercancel', up);
  };
  const keyStep = step || (max - min) / 20;
  const onKeyDown = (e) => {
    if (disabled) return;
    let next = null;
    if (e.key === 'ArrowRight' || e.key === 'ArrowUp') next = v + keyStep;
    else if (e.key === 'ArrowLeft' || e.key === 'ArrowDown') next = v - keyStep;
    else if (e.key === 'Home') next = min;
    else if (e.key === 'End') next = max;
    if (next === null) return;
    e.preventDefault();
    if (step) next = Math.round(next / step) * step;
    next = Math.min(max, Math.max(min, next));
    if (value === undefined) setInner(next);
    onChange && onChange(next);
    onCommit && onCommit(next);
  };
  return (
    <div
      style={{
        display: 'inline-flex',
        flexDirection: 'column',
        gap: 'var(--label-gap)',
        width,
        opacity: disabled ? 0.45 : 1,
        ...style,
      }}
    >
      <div
        ref={ref}
        role="slider"
        tabIndex={disabled ? -1 : 0}
        aria-label={label || undefined}
        aria-valuemin={min}
        aria-valuemax={max}
        aria-valuenow={v}
        aria-disabled={disabled || undefined}
        onPointerDown={down}
        onKeyDown={onKeyDown}
        style={{
          position: 'relative',
          height: 24,
          cursor: disabled ? 'not-allowed' : 'pointer',
          touchAction: 'none',
        }}
      >
        <div
          style={{
            position: 'absolute',
            left: 0,
            right: 0,
            top: 10,
            height: 4,
            borderRadius: 2,
            background: 'var(--platinum-800)',
            boxShadow: 'inset 0 1px 1px #000',
          }}
        />
        <div
          style={{
            position: 'absolute',
            left: `calc(${pct * 100}% - 7px)`,
            top: 0,
            width: 14,
            height: 24,
            boxSizing: 'border-box',
            borderRadius: 3,
            background: 'var(--surface-raised)',
            border: '1px solid var(--border-ink)',
            boxShadow: 'var(--shadow-control)',
            display: 'flex',
            justifyContent: 'center',
          }}
        >
          <span
            style={{
              width: 2,
              height: '100%',
              background: 'var(--signal-orange)',
            }}
          />
        </div>
      </div>
      {label ? (
        <div
          style={{
            display: 'flex',
            justifyContent: 'space-between',
            font: 'var(--type-label)',
            color: 'var(--text-label)',
          }}
        >
          <span>{label}</span>
          <span
            style={{
              fontVariantNumeric: 'tabular-nums',
              color: 'var(--text-1)',
            }}
          >
            {format ? format(v) : v.toFixed(2)}
          </span>
        </div>
      ) : null}
    </div>
  );
}

export { Slider };
