import { Window } from './Window';
import { Icon } from '../core/Icon';

function Dialog({ open = true, title, icon, children, actions, onClose, width = 420, inline = false }) {
  if (!open) return null;
  const box = (
    <Window
      title={title}
      onClose={onClose}
      width={width}
      style={{
        maxWidth: '100%',
        maxHeight: inline ? undefined : '100%',
      }}
      bodyStyle={{
        display: 'flex',
        flexDirection: 'column',
        overflow: 'hidden',
      }}
    >
      {/* Padding lives on the scroll container so focus rings/outlines/swatches are never clipped. */}
      <div
        style={{
          flex: '1 1 auto',
          minHeight: 0,
          overflowY: 'auto',
          padding: '20px',
        }}
      >
        <div
          style={{
            display: 'flex',
            alignItems: 'flex-start',
            gap: 16,
          }}
        >
          {icon ? (
            <span
              style={{
                color: 'var(--text-1)',
                flexShrink: 0,
              }}
            >
              <Icon name={icon} size={32} />
            </span>
          ) : null}
          <div
            style={{
              flex: 1,
              minWidth: 0,
              font: 'var(--type-body-s)',
              color: 'var(--text-2)',
            }}
          >
            {children}
          </div>
        </div>
      </div>
      {actions ? (
        <div
          style={{
            flexShrink: 0,
            display: 'flex',
            justifyContent: 'flex-end',
            alignItems: 'center',
            gap: 10,
            padding: '12px 20px 16px',
            borderTop: '1px solid var(--border-hair)',
          }}
        >
          {actions}
        </div>
      ) : null}
    </Window>
  );
  if (inline) return box;
  return (
    <div
      role="dialog"
      aria-modal="true"
      onClick={(e) => {
        if (e.target === e.currentTarget && onClose) onClose();
      }}
      style={{
        position: 'fixed',
        inset: 0,
        zIndex: 100,
        display: 'flex',
        alignItems: 'center',
        justifyContent: 'center',
        padding: 'clamp(12px, 3vw, 24px)',
        background: 'rgba(222,218,209,.6)',
        backdropFilter: 'grayscale(1)',
      }}
    >
      {box}
    </div>
  );
}

export { Dialog };
