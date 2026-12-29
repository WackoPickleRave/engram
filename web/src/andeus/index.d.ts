import type React from "react";

export interface ButtonProps extends Omit<React.ButtonHTMLAttributes<HTMLButtonElement>, "type"> {
  variant?: "primary" | "secondary" | "ink" | "ghost";
  size?: "s" | "m" | "l";
  isDefault?: boolean;
  round?: boolean;
  icon?: string;
  iconRight?: string;
  fullWidth?: boolean;
  disabled?: boolean;
  type?: "button" | "submit" | "reset";
  children?: React.ReactNode;
  style?: React.CSSProperties;
}

export const Button: React.FC<ButtonProps>;

export const Icon: React.FC<{ name: string; size?: number; color?: string; style?: React.CSSProperties }>;

export interface IconButtonProps extends React.ButtonHTMLAttributes<HTMLButtonElement> {
  icon: string;
  label?: string;
  variant?: "secondary" | "primary" | "ink" | "ghost";
  size?: "s" | "m" | "l";
  round?: boolean;
  active?: boolean;
}
export const IconButton: React.FC<IconButtonProps>;

export const Card: React.FC<{
  title?: React.ReactNode;
  label?: React.ReactNode;
  action?: React.ReactNode;
  variant?: "raised" | "inset" | "outline";
  padding?: number;
  children?: React.ReactNode;
  style?: React.CSSProperties;
}>;

export const Screen: React.FC<{
  label?: React.ReactNode;
  children?: React.ReactNode;
  width?: number | string;
  height?: number | string;
  padding?: number;
  style?: React.CSSProperties;
}>;

export const Dialog: React.FC<{
  open?: boolean;
  title?: React.ReactNode;
  icon?: string;
  children?: React.ReactNode;
  actions?: React.ReactNode;
  onClose?: () => void;
  width?: number | string;
  inline?: boolean;
}>;

export const Window: React.FC<{
  title?: React.ReactNode;
  onClose?: () => void;
  width?: number | string;
  children?: React.ReactNode;
  style?: React.CSSProperties;
}>;

export const Tabs: React.FC<{
  tabs: Array<{ value: string; label: React.ReactNode } | string>;
  value?: string;
  defaultValue?: string;
  onChange?: (val: string) => void;
  style?: React.CSSProperties;
}>;

export const Segmented: React.FC<{
  options: Array<
    | {
        value: string;
        label: React.ReactNode;
        disabled?: boolean;
        title?: string;
        tooltip?: React.ReactNode;
      }
    | string
  >;
  value?: string;
  defaultValue?: string;
  onChange?: (val: string) => void;
  size?: "s" | "m";
  label?: React.ReactNode;
  style?: React.CSSProperties;
}>;

export const Switch: React.FC<{
  checked?: boolean;
  defaultChecked?: boolean;
  onChange?: (checked: boolean) => void;
  label?: React.ReactNode;
  led?: boolean;
  disabled?: boolean;
  style?: React.CSSProperties;
  'aria-label'?: string;
}>;

export const Slider: React.FC<{
  value?: number;
  defaultValue?: number;
  min?: number;
  max?: number;
  step?: number;
  onChange?: (val: number) => void;
  onCommit?: (val: number) => void;
  disabled?: boolean;
  label?: React.ReactNode;
  format?: (val: number) => string;
  width?: number | string;
  style?: React.CSSProperties;
}>;

export interface InputProps
  extends Omit<
    React.InputHTMLAttributes<HTMLInputElement>,
    "size" | "onChange" | "value" | "defaultValue"
  > {
  label?: React.ReactNode;
  hint?: React.ReactNode;
  error?: React.ReactNode;
  icon?: string;
  suffix?: React.ReactNode;
  size?: "s" | "m" | "l";
  value?: string;
  defaultValue?: string;
  numeric?: boolean;
  onChange?: (val: string) => void;
  style?: React.CSSProperties;
  inputStyle?: React.CSSProperties;
}

export const Input: React.FC<InputProps>;

export const Select: React.FC<{
  label?: React.ReactNode;
  hint?: React.ReactNode;
  error?: React.ReactNode;
  options: Array<{ value: string; label: string } | string>;
  value?: string;
  defaultValue?: string;
  onChange?: (e: React.ChangeEvent<HTMLSelectElement>) => void;
  size?: "s" | "m" | "l";
  disabled?: boolean;
  style?: React.CSSProperties;
}>;

export const MultiSelect: React.FC<{
  label?: React.ReactNode;
  hint?: React.ReactNode;
  error?: React.ReactNode;
  options: Array<{ value: string; label: string } | string>;
  value?: string[];
  defaultValue?: string[];
  onChange?: (values: string[]) => void;
  placeholder?: string;
  size?: "s" | "m" | "l";
  max?: number;
  searchable?: boolean;
  disabled?: boolean;
  width?: number | string;
  style?: React.CSSProperties;
}>;

export const Badge: React.FC<{
  tone?: "neutral" | "ink" | "accent" | "positive" | "negative";
  led?: boolean;
  children?: React.ReactNode;
  style?: React.CSSProperties;
}>;

export const Tag: React.FC<{
  children?: React.ReactNode;
  color?: string;
  onRemove?: () => void;
  style?: React.CSSProperties;
}>;

export const Metric: React.FC<{
  value: React.ReactNode;
  label?: React.ReactNode;
  delta?: React.ReactNode;
  tone?: "neutral" | "positive" | "negative" | "accent";
  style?: React.CSSProperties;
}>;
