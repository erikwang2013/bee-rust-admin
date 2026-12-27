import { useCallback, useRef, useState } from 'react';
import { App } from 'antd';
import { DownloadError } from '../api/download';
import { useI18n } from '../i18n';

/**
 * 下载按钮的 loading + 失败提示：DownloadError（200 JSON 信封）拦截器不会提示，
 * 这里补 toast；HTTP 错误拦截器已提示过，不重复弹。busy 时忽略重入。
 */
export function useDownload(): {
  busy: string | null;
  run: (key: string, fn: () => Promise<void>) => Promise<void>;
} {
  const { message } = App.useApp();
  const { t } = useI18n();
  const [busy, setBusy] = useState<string | null>(null);
  const running = useRef(false);

  const run = useCallback(async (key: string, fn: () => Promise<void>) => {
    if (running.current) return;
    running.current = true;
    setBusy(key);
    try {
      await fn();
    } catch (e) {
      if (e instanceof DownloadError) message.error(e.message || t('common.export_failed'));
    } finally {
      running.current = false;
      setBusy(null);
    }
  }, [message, t]);

  return { busy, run };
}
