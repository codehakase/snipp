import { useState, useEffect, useRef, useCallback } from 'react';
import { listen, emit } from '@/lib/tauri';
import { debugLog } from '@/lib/utils';
import type { EditorData } from '@/types';
import type { CanvasRef } from '@/components/editor/AnnotationCanvas';

export const useEditor = () => {
  const [editorData, setEditorData] = useState<EditorData | null>(null);
  const canvasRef = useRef<CanvasRef>(null);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;

    const setupListener = async () => {
      try {
        const stopListening = await listen('editor-data', (data) => {
          if (disposed || !data || typeof data.base64_image !== 'string' ||
              !data.base64_image || typeof data.gradient_id !== 'string' ||
              !Number.isSafeInteger(data.timestamp) || data.timestamp <= 0) return;

          setEditorData(current => current ?? data);
        });
        if (disposed) {
          stopListening();
          return;
        }

        unlisten = stopListening;
        await emit('editor-ready', {});
      } catch (error) {
        if (!disposed) debugLog('Failed to set up editor listener:', error);
      }
    };

    void setupListener();

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  const exportCanvas = useCallback(async (): Promise<string | null> => {
    if (!canvasRef.current) return null;

    const dataUrl = canvasRef.current.exportToDataURL();
    if (!dataUrl) return null;

    // Remove data:image/png;base64, prefix
    return dataUrl.replace(/^data:image\/png;base64,/, '');
  }, []);

  return {
    editorData,
    canvasRef,
    exportCanvas,
  };
};
