import catalog from '@/shared/screenshot-backgrounds.json';

export const defaultFramePadding = catalog.padding;
export const defaultFrameRadius = catalog.radius;

export const gradientPresets = catalog.presets.map(({ id, label, angle, start, end }) => ({
  id,
  label,
  value: `linear-gradient(${angle}deg, ${start} 0%, ${end} 100%)`,
}));

const defaultPreset = gradientPresets.find(({ id }) => id === catalog.defaultId) ?? gradientPresets[0];

export const getGradientPreset = (id: string) =>
  gradientPresets.find(preset => preset.id === id) ?? defaultPreset;
