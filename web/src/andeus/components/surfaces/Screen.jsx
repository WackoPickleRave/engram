/** A small live display set into a recessed bezel. One screen = one job. */
function Screen({ label, children, width, height, padding = 12, style }) {
  const isFill = height === '100%';
  return (
    <div
      style={{
        display: isFill ? 'flex' : 'inline-flex',
        flexDirection: 'column',
        alignItems: 'stretch',
        gap: 'var(--label-gap)',
        width,
        ...(isFill ? { flex: 1, minHeight: 0, height: '100%' } : null),
      }}
    >
      <div
        style={{
          padding: 'var(--screen-bezel-pad, 5px)',
          borderRadius: 'var(--screen-bezel-radius, 8px)',
          background: 'var(--surface-inset)',
          boxShadow: 'var(--shadow-bezel)',
          ...(isFill
            ? { flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column' }
            : null),
        }}
      >
        <div
          style={{
            position: 'relative',
            height,
            padding,
            boxSizing: 'border-box',
            background: 'var(--screen-glass), var(--screen-pixels), var(--surface-screen)',
            color: 'var(--screen-ink)',
            borderRadius: 3,
            boxShadow: 'var(--shadow-screen)',
            font: '500 12px/1.3 var(--font-sans)',
            fontVariantNumeric: 'tabular-nums',
            overflow: 'hidden',
            ...(isFill ? { flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column' } : null),
            ...style,
          }}
        >
          {children}
        </div>
      </div>
      {label ? (
        <span
          style={{
            font: 'var(--type-label)',
            letterSpacing: 'var(--tracking-label)',
            color: 'var(--text-label)',
            textAlign: 'center',
          }}
        >
          {label}
        </span>
      ) : null}
    </div>
  );
}

export { Screen };
