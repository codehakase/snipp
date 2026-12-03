import { useEffect, useId, useState, type ReactNode } from 'react';
import {
  AlertCircle, Camera, Check, ChevronRight, EyeOff, Folder, Keyboard, Layers2,
  Monitor, Scan, X,
} from 'lucide-react';
import { invoke } from '@/lib/tauri';
import { debugLog } from '@/lib/utils';
import { getGradientPreset, gradientPresets } from '@/lib/screenshotBackgrounds';
import type { AppConfig } from '@/types';
import './Dashboard.css';

const formatHotkeyForDisplay = (hotkey: string): string => {
  return hotkey
    .replace(/CommandOrControl/g, '⌘')  // legacy / cross-platform
    .replace(/Super/g, '⌘')             // Command key (macOS)
    .replace(/Control/g, '⌃')
    .replace(/Ctrl/g, '⌃')
    .replace(/Shift/g, '⇧')
    .replace(/Alt/g, '⌥')
    .replace(/Comma/g, ',')
    .replace(/Period/g, '.')
    .replace(/\+/g, ' ');
};

const parseHotkeyFromDisplay = (displayHotkey: string): string => {
  return displayHotkey
    .replace(/⌘/g, 'Super')
    .replace(/⌃/g, 'Ctrl')
    .replace(/⇧/g, 'Shift')
    .replace(/⌥/g, 'Alt')
    .replace(/ /g, '+');
};

// Resolve the physical key (event.code) to a hotkey token, immune to Shift
// rewriting the character (the hyper chord always holds Shift, turning 1 -> "!").
// Restricted to the set the backend/plugin already handle.
const codeToKey = (code: string): string | null => {
  if (/^Key[A-Z]$/.test(code))  return code.slice(3);   // KeyX   -> X
  if (/^Digit[0-9]$/.test(code)) return code.slice(5);   // Digit1 -> 1
  if (/^F\d{1,2}$/.test(code))   return code;            // F1..F12
  if (code === 'Comma')  return 'Comma';
  if (code === 'Period') return 'Period';
  return null;
};

const MODIFIER_KEYS = new Set(['Meta', 'Control', 'Shift', 'Alt']);

const sections = [
  { id: 'capture', label: 'Capture', icon: Scan },
  { id: 'backgrounds', label: 'Backgrounds', icon: Layers2 },
  { id: 'shortcuts', label: 'Shortcuts', icon: Keyboard },
  { id: 'storage', label: 'Storage', icon: Folder },
] as const;

function SettingRow({ title, description, children }: {
  title: string;
  description?: string;
  children: ReactNode;
}) {
  return (
    <div className="preferences-row">
      <div className="preferences-row-copy">
        <p className="preferences-row-title">{title}</p>
        {description && <p className="preferences-description">{description}</p>}
      </div>
      {children}
    </div>
  );
}

function Toggle({ label, description, checked, onChange }: {
  label: string;
  description: string;
  checked: boolean;
  onChange: (checked: boolean) => void;
}) {
  const descriptionId = useId();
  return (
    <label className="preferences-row preferences-toggle">
      <span className="preferences-row-copy">
        <span className="preferences-row-title">{label}</span>
        <span id={descriptionId} className="preferences-description">{description}</span>
      </span>
      <input type="checkbox" role="switch" aria-label={label} aria-describedby={descriptionId} checked={checked}
        onChange={event => onChange(event.target.checked)} />
      <span className="preferences-switch" aria-hidden="true" />
    </label>
  );
}

export function Dashboard() {
  const [section, setSection] = useState<(typeof sections)[number]['id']>('capture');
  const [config, setConfig] = useState<AppConfig | null>(null);
  const [originalConfig, setOriginalConfig] = useState<AppConfig | null>(null);
  const [isSaving, setIsSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);
  const [editingShortcut, setEditingShortcut] = useState(false);
  const [tempHotkey, setTempHotkey] = useState('');
  const [captureInProgress, setCaptureInProgress] = useState(false);
  const hasChanges = JSON.stringify(config) !== JSON.stringify(originalConfig);

  useEffect(() => {
    let disposed = false;
    invoke('get_config').then(loadedConfig => {
      if (disposed) return;
      setConfig(loadedConfig);
      setOriginalConfig(loadedConfig);
    }).catch(loadError => {
      if (disposed) return;
      setError('Could not load preferences.');
      debugLog('Failed to load preferences:', loadError);
    });
    return () => { disposed = true; };
  }, []);

  useEffect(() => {
    if (!saved) return;
    const timeout = setTimeout(() => setSaved(false), 3000);
    return () => clearTimeout(timeout);
  }, [saved]);

  const updateDraft = (updates: Partial<AppConfig>) => {
    setConfig(current => current ? { ...current, ...updates } : current);
    setError(null);
    setSaved(false);
  };

  const save = async () => {
    if (!config || isSaving) return;
    setIsSaving(true);
    setError(null);
    try {
      await invoke('update_config', { newConfig: config });
      setOriginalConfig(config);
      setSaved(true);
    } catch (saveError) {
      setError('Could not save preferences. Please try again.');
      debugLog('Failed to save preferences:', saveError);
    } finally {
      setIsSaving(false);
    }
  };

  const browse = async () => {
    try {
      const folder = await invoke('choose_save_location');
      if (folder) updateDraft({ default_save_location: folder });
    } catch (browseError) {
      setError('Could not choose a save folder.');
      debugLog('Failed to choose save location:', browseError);
    }
  };

  useEffect(() => {
    if (!editingShortcut) return;

    const handleKeyDown = (event: KeyboardEvent) => {
      event.preventDefault();
      if (event.key === 'Escape') {
        setEditingShortcut(false);
        return;
      }

      const modifiers: string[] = [];
      if (event.ctrlKey) modifiers.push('⌃');
      if (event.altKey) modifiers.push('⌥');
      if (event.shiftKey) modifiers.push('⇧');
      if (event.metaKey) modifiers.push('⌘');

      const key = MODIFIER_KEYS.has(event.key) ? null : codeToKey(event.code);
      if (!key || !modifiers.length) {
        setTempHotkey(modifiers.join(' '));
        return;
      }

      const hotkey = parseHotkeyFromDisplay([...modifiers, key].join(' '));
      setConfig(current => current ? { ...current, capture_hotkey: hotkey } : current);
      setError(null);
      setSaved(false);
      setEditingShortcut(false);
    };

    window.addEventListener('keydown', handleKeyDown);
    return () => window.removeEventListener('keydown', handleKeyDown);
  }, [editingShortcut]);

  const capture = async (command: 'capture_screenshot' | 'capture_full_screen') => {
    setCaptureInProgress(true);
    setError(null);
    try {
      await invoke(command);
    } catch (captureError) {
      if (command === 'capture_full_screen' || captureError !== 'Screenshot capture was cancelled or failed') {
        setError('Could not capture the screen.');
      }
      debugLog('Failed to capture screenshot:', captureError);
    } finally {
      setCaptureInProgress(false);
    }
  };

  const hideWindow = async () => {
    try {
      await invoke('hide_window');
    } catch (hideError) {
      setError('Could not hide the window.');
      debugLog('Failed to hide window:', hideError);
    }
  };

  const selectedGradient = config ? getGradientPreset(config.default_gradient_id) : null;
  const activeSection = sections.find(item => item.id === section);

  return (
    <div className="preferences">
      <aside className="preferences-sidebar">
        <div className="preferences-brand">
          <span className="preferences-brand-icon"><Camera size={16} aria-hidden="true" /></span>
          <span>Snipp</span>
        </div>
        <nav aria-label="Preferences">
          {sections.map(({ id, label, icon: Icon }) => (
            <button key={id} type="button" aria-current={section === id ? 'page' : undefined}
              onClick={() => { setSection(id); setEditingShortcut(false); }}>
              <Icon size={16} aria-hidden="true" />
              <span>{label}</span>
            </button>
          ))}
        </nav>
        <button type="button" className="preferences-hide" onClick={hideWindow}>
          <EyeOff size={16} aria-hidden="true" /> <span>Hide to menu bar</span>
        </button>
      </aside>

      <main className="preferences-main" aria-labelledby="preferences-heading">
        <header className="preferences-header">
          <span>Preferences</span>
          <ChevronRight size={13} aria-hidden="true" />
          <h1 id="preferences-heading">{activeSection?.label}</h1>
        </header>

        <div className="preferences-scroll">
          {error && <p className="preferences-error" role="alert"><AlertCircle size={16} aria-hidden="true" />{error}</p>}
          {!config && !error && <p role="status" className="preferences-description">Loading preferences...</p>}
          {config && (
            <fieldset className="preferences-settings" disabled={isSaving}>
              {section === 'capture' && (
                <>
                  <section aria-labelledby="quick-capture-heading">
                    <h2 id="quick-capture-heading">Quick capture</h2>
                    <div className="preferences-actions">
                      <button type="button" disabled={captureInProgress} onClick={() => capture('capture_screenshot')}>
                        <span className="preferences-action-icon"><Scan size={19} aria-hidden="true" /></span>
                        <span className="preferences-row-title">Capture area</span>
                        <kbd>{formatHotkeyForDisplay(originalConfig?.capture_hotkey ?? config.capture_hotkey)}</kbd>
                      </button>
                      <button type="button" disabled={captureInProgress} onClick={() => capture('capture_full_screen')}>
                        <span className="preferences-action-icon"><Monitor size={19} aria-hidden="true" /></span>
                        <span className="preferences-row-title">Capture full screen</span>
                      </button>
                    </div>
                  </section>
                  <section aria-labelledby="clipboard-heading">
                    <h2 id="clipboard-heading">Clipboard</h2>
                    <div className="preferences-group">
                      <Toggle label="Auto-copy after capture" description="Copy new screenshots to the clipboard."
                        checked={config.auto_copy_after_capture}
                        onChange={checked => updateDraft({ auto_copy_after_capture: checked })} />
                      <Toggle label="Auto-copy after editing" description="Copy edited screenshots when you save them."
                        checked={config.auto_copy_after_edit}
                        onChange={checked => updateDraft({ auto_copy_after_edit: checked })} />
                    </div>
                  </section>
                </>
              )}

              {section === 'backgrounds' && selectedGradient && (
                <>
                  <section aria-labelledby="default-gradient-heading">
                    <h2 id="default-gradient-heading">Default gradient</h2>
                    <div className="preferences-gradient-preview" style={{ backgroundImage: selectedGradient.value }} aria-hidden="true">
                      <div className="preferences-preview-window">
                        <div><i /><i /><i /></div>
                        <Camera size={23} />
                      </div>
                    </div>
                    <div className="preferences-preset-header">
                      <span className="preferences-description">Used when you open a capture in the editor.</span>
                      <span className="preferences-preset-name">{selectedGradient.label}</span>
                    </div>
                    <div className="preferences-swatches" role="radiogroup" aria-labelledby="default-gradient-heading">
                      {gradientPresets.map(preset => (
                        <label key={preset.id} title={preset.label}>
                          <input type="radio" name="default-gradient" aria-label={preset.label}
                            checked={preset.id === selectedGradient.id}
                            onChange={() => updateDraft({ default_gradient_id: preset.id })} />
                          <span style={{ backgroundImage: preset.value }} />
                        </label>
                      ))}
                    </div>
                  </section>
                  <section aria-labelledby="automatic-heading">
                    <h2 id="automatic-heading">New captures</h2>
                    <div className="preferences-group">
                      <Toggle label="Apply default background to captures"
                        description="Include the gradient in previews, copies, saves, and drags."
                        checked={config.auto_apply_capture_background}
                        onChange={checked => updateDraft({ auto_apply_capture_background: checked })} />
                    </div>
                  </section>
                </>
              )}

              {section === 'shortcuts' && (
                <section aria-labelledby="global-shortcuts-heading">
                  <h2 id="global-shortcuts-heading">Global shortcuts</h2>
                  <div className="preferences-group">
                    <SettingRow title="Capture area" description="Start an area selection from any app.">
                      {editingShortcut ? (
                        <span className="preferences-shortcut-recording">
                          <kbd role="status">{tempHotkey || 'Press keys...'}</kbd>
                          <button type="button" className="preferences-button" aria-label="Cancel shortcut recording"
                            onClick={() => setEditingShortcut(false)}><X size={14} /></button>
                        </span>
                      ) : (
                        <button type="button" className="preferences-button"
                          aria-label={`Edit capture shortcut (${formatHotkeyForDisplay(config.capture_hotkey)})`}
                          onClick={() => { setTempHotkey(''); setEditingShortcut(true); }}>
                          <kbd>{formatHotkeyForDisplay(config.capture_hotkey)}</kbd>
                        </button>
                      )}
                    </SettingRow>
                  </div>
                </section>
              )}

              {section === 'storage' && (
                <section aria-labelledby="output-heading">
                  <h2 id="output-heading">Screenshot files</h2>
                  <div className="preferences-group">
                    <SettingRow title="Save location" description={config.default_save_location}>
                      <button type="button" className="preferences-button" onClick={browse}>
                        <Folder size={14} aria-hidden="true" /> Browse
                      </button>
                    </SettingRow>
                  </div>
                </section>
              )}
            </fieldset>
          )}
        </div>

        <footer className="preferences-footer">
          <div className="preferences-support">
            <a href="https://github.com/codehakase/snipp/issues/new?template=feature_request.md" target="_blank" rel="noopener noreferrer">Suggest a feature</a>
            <a href="https://github.com/codehakase/snipp/issues/new?template=bug_report.md" target="_blank" rel="noopener noreferrer">Report a bug</a>
          </div>
          {hasChanges ? (
            <div className="preferences-save">
              <button type="button" className="preferences-button" disabled={isSaving}
                onClick={() => { setConfig(originalConfig); setError(null); setEditingShortcut(false); }}>Reset</button>
              <button type="button" className="preferences-button preferences-primary" disabled={isSaving || editingShortcut}
                onClick={save}>{isSaving ? 'Saving...' : 'Save changes'}</button>
            </div>
          ) : saved && <span className="preferences-saved" role="status"><Check size={14} /> Changes saved</span>}
        </footer>
      </main>
    </div>
  );
}
