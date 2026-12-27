import dayjs from 'dayjs';
import { t } from '../i18n';
import { http } from './client';

/** 200 响应体其实是错误信封：调用方需要单独 toast（HTTP 错误拦截器已提示过）。 */
export class DownloadError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'DownloadError';
  }
}

/**
 * 带 Bearer 的附件下载：window.open 不会带 Authorization 头，所以走 axios 取 blob，
 * 再用临时 <a download> 落盘。文件名形如 admins-20261006.csv。
 */
export async function downloadCsv(url: string, params: object | undefined, name: string) {
  const res = await http.blob(url, params);
  const blob = res.data;

  // 后端出错时可能仍以 200 回一个 JSON 信封，直接落盘会得到一份假 CSV
  if (blob.type.includes('json')) {
    let msg = t('common.export_failed');
    try {
      const body = JSON.parse(await blob.text()) as { msg?: string };
      if (body.msg) msg = body.msg;
    } catch {
      // 坏 JSON 也按下载失败反馈，不能静默无反应
    }
    throw new DownloadError(msg);
  }

  const href = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = href;
  a.download = `${name}-${dayjs().format('YYYYMMDD')}.csv`;
  a.click();
  URL.revokeObjectURL(href);
}
