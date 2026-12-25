import React from 'react';
import { Icon } from '../core/Icon';

const { useState } = React;
/** Row of interlocking keys; the selected key stays pressed in with an orange pip. */
function Segmented({ options = [], value, defaultValue, onChange, size = 'm', label, style }) {
  const [inner, setInner] = useState(defaultValue ?? (options[0] && (options[0].value ?? options[0])));
  const [hoveredTip, setHoveredTip] = useState(null);
  const cur = value ?? inner;
  const h = size === 's' ? 24 : 32;
  return (
    <div
      style={{
        display: 'inline-flex',
        flexDirection: 'column',
        alignItems: 'center',
        gap: 'var(--label-gap)',
        ...style,
      }}
    >
      <div
        role="tablist"
        style={{
          display: 'inline-flex',
          border: '1px solid var(--border-ink)',
          borderRadius: 'var(--radius-control)',
          overflow: 'visible',
          boxShadow: '0 1px 0 rgba(27,26,24,.18)',
        }}
      >
        {options.map((o, i) => {
          const v = o.value ?? o;
          const l = o.label ?? (o.icon ? null : o);
          const on = v === cur;
          const isDisabled = Boolean(o.disabled);
          const isFirst = i === 0;
          const isLast = i === options.length - 1;
          const btn = (
            <button
              key={v}
              type="button"
              role="tab"
              aria-selected={on}
              disabled={isDisabled}
              aria-disabled={isDisabled || undefined}
              title={!o.tooltip ? o.title : undefined}
              onClick={() => {
                if (isDisabled) return;
                if (value === undefined) setInner(v);
                onChange && onChange(v);
              }}
              style={{
                position: 'relative',
                height: h,
                padding: `0 ${size === 's' ? 10 : 14}px`,
                display: 'inline-flex',
                alignItems: 'center',
                gap: 6,
                font: `${on ? 600 : 500} ${size === 's' ? 12 : 13}px/1 var(--font-sans)`,
                color: 'var(--text-1)',
                opacity: isDisabled ? 0.45 : 1,
                border: 0,
                borderLeft: i ? '1px solid var(--border-ink)' : 0,
                borderTopLeftRadius: isFirst ? 'calc(var(--radius-control) - 1px)' : 0,
                borderBottomLeftRadius: isFirst ? 'calc(var(--radius-control) - 1px)' : 0,
                borderTopRightRadius: isLast ? 'calc(var(--radius-control) - 1px)' : 0,
                borderBottomRightRadius: isLast ? 'calc(var(--radius-control) - 1px)' : 0,
                cursor: isDisabled ? 'not-allowed' : 'pointer',
                background: on ? 'var(--platinum-300)' : 'var(--surface-raised)',
                boxShadow: on ? 'var(--shadow-control-press)' : 'inset 0 1px 0 rgba(255,255,255,.75)',
              }}
            >
              {o.icon ? <Icon name={o.icon} size={16} /> : null}
              {l}
              {on ? (
                <span
                  style={{
                    position: 'absolute',
                    top: 3,
                    right: 3,
                    width: 4,
                    height: 4,
                    borderRadius: 4,
                    background: 'var(--signal-orange)',
                  }}
                />
              ) : null}
            </button>
          );

          if (!o.tooltip) return btn;

          const tipVisible = hoveredTip === v;
          return (
            <span
              key={v}
              title={o.title}
              style={{ position: 'relative', display: 'inline-flex' }}
              onMouseEnter={() => setHoveredTip(v)}
              onMouseLeave={() => setHoveredTip((curTip) => (curTip === v ? null : curTip))}
              onFocus={() => setHoveredTip(v)}
              onBlur={(e) => {
                if (!e.currentTarget.contains(e.relatedTarget)) {
                  setHoveredTip((curTip) => (curTip === v ? null : curTip));
                }
              }}
            >
              {btn}
              {tipVisible ? (
                <div
                  role="tooltip"
                  style={{
                    position: 'absolute',
                    top: '100%',
                    left: '50%',
                    transform: 'translateX(-50%)',
                    paddingTop: 6,
                    zIndex: 40,
                    minWidth: 240,
                    maxWidth: 320,
                  }}
                >
                  <div
                    style={{
                      padding: '8px 10px',
                      borderRadius: 6,
                      border: '1px solid var(--border-ink)',
                      background: 'var(--surface-raised)',
                      color: 'var(--text-1)',
                      boxShadow: 'var(--shadow-floating, 0 8px 20px rgba(0,0,0,.16))',
                      fontSize: 12,
                      lineHeight: 1.4,
                      whiteSpace: 'normal',
                      textAlign: 'left',
                    }}
                  >
                    {o.tooltip}
                  </div>
                </div>
              ) : null}
            </span>
          );
        })}
      </div>
      {label ? (
        <span
          style={{
            font: 'var(--type-label)',
            color: 'var(--text-label)',
          }}
        >
          {label}
        </span>
      ) : null}
    </div>
  );
}

export { Segmented };
