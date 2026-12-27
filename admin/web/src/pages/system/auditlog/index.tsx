import { useCallback, useEffect, useState } from 'react';
import { App, Button, DatePicker, Input, Popconfirm, Select, Space, Table, Tag, Tooltip } from 'antd';
import DeleteOutlined from '@ant-design/icons/es/icons/DeleteOutlined';
import DownloadOutlined from '@ant-design/icons/es/icons/DownloadOutlined';
import ReloadOutlined from '@ant-design/icons/es/icons/ReloadOutlined';
import type { ColumnsType } from 'antd/es/table';
import { auditLogApi, type AuditLogQuery } from '../../../api/auditLog';
import { downloadCsv } from '../../../api/download';
import type { AuditLog } from '../../../api/types';
import Auth from '../../../auth/Auth';
import { changesText } from '../../../auditdiff';
import { useDownload } from '../../../hooks/useDownload';
import { useI18n } from '../../../i18n';
import { AUDIT_MODULES as MODULE_KEYS } from './modules';

export default function AuditLogPage() {
  const { message } = App.useApp();
  const { t } = useI18n();
  const { busy: downloading, run: runDownload } = useDownload();
  const [query, setQuery] = useState<AuditLogQuery>({ page: 1, size: 10 });
  const [rows, setRows] = useState<AuditLog[]>([]);
  const [total, setTotal] = useState(0);
  const [loading, setLoading] = useState(false);

  const load = useCallback(async (q: AuditLogQuery) => {
    setLoading(true);
    try {
      const res = await auditLogApi.list(q);
      setRows(res.list);
      setTotal(res.total);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => { void load(query); }, [query, load]);

  const clear = async () => {
    const res = await auditLogApi.clear(query);
    message.success(t('auditlog.cleared', { n: res.deleted }));
    void load(query);
  };

  const columns: ColumnsType<AuditLog> = [
    { title: t('field.id'), dataIndex: 'id', width: 70 },
    { title: t('field.username'), dataIndex: 'username' },
    { title: t('field.module'), dataIndex: 'module', width: 100 },
    { title: t('field.action'), dataIndex: 'action', width: 140 },
    {
      title: t('field.request'), dataIndex: 'path', width: 260, ellipsis: true,
      render: (v: string, row) => <span>{row.method} {v}</span>,
    },
    {
      title: t('field.status'), dataIndex: 'status', width: 80,
      render: (v: number) => (
        <Tag color={v === 1 ? 'green' : 'red'}>{v === 1 ? t('common.success') : t('common.failed')}</Tag>
      ),
    },
    { title: t('field.desc'), dataIndex: 'msg' },
    {
      // 变更摘要（项 8）：一行「字段: 旧 → 新」，悬浮/聚焦看全文（表格里塞 JSON 会撑爆行高）
      title: t('field.changes'), dataIndex: 'changes', width: 240, ellipsis: true,
      render: (_, row) => {
        const text = changesText(row.changes, t);
        const el = <span>{text}</span>;
        return text ? <Tooltip title={text}>{el}</Tooltip> : el;
      },
    },
    {
      title: t('field.duration'), dataIndex: 'duration_ms', width: 90,
      render: (v: number) => `${v} ms`,
    },
    { title: t('field.ip'), dataIndex: 'ip', width: 140 },
    { title: t('field.time'), dataIndex: 'created_at', width: 170 },
  ];

  return (
    <>
      <Space style={{ marginBottom: 16 }} wrap>
        <Input.Search
          placeholder={t('field.username')} allowClear style={{ width: 200 }}
          onSearch={(v) => setQuery((q) => ({ ...q, username: v || undefined, page: 1 }))}
        />
        <Select
          placeholder={t('field.module')} allowClear style={{ width: 140 }}
          options={Object.entries(MODULE_KEYS).map(([value, key]) => ({ value, label: t(key) }))}
          onChange={(v) => setQuery((q) => ({ ...q, module: v, page: 1 }))}
        />
        <Select
          placeholder={t('field.status')} allowClear style={{ width: 120 }}
          options={[{ value: 1, label: t('common.success') }, { value: 0, label: t('common.failed') }]}
          onChange={(v) => setQuery((q) => ({ ...q, status: v, page: 1 }))}
        />
        <DatePicker.RangePicker
          showTime
          placeholder={[t('field.started_at'), t('field.ended_at')]}
          onChange={(v) => setQuery((q) => ({
            ...q,
            start: v?.[0]?.format('YYYY-MM-DD HH:mm:ss'),
            end: v?.[1]?.format('YYYY-MM-DD HH:mm:ss'),
            page: 1,
          }))}
        />
        <Button icon={<ReloadOutlined />} onClick={() => void load(query)}>{t('common.refresh')}</Button>
        <Button
          icon={<DownloadOutlined />}
          loading={downloading === 'audit-export'}
          onClick={() => void runDownload('audit-export', () => downloadCsv('/audit-logs/export', query, 'audit-logs'))}
        >
          {t('common.export')}
        </Button>
        <Auth code="system:auditlog:remove">
          <Popconfirm title={t('auditlog.clear_confirm')} onConfirm={() => void clear()}>
            <Button danger icon={<DeleteOutlined />}>{t('common.clear')}</Button>
          </Popconfirm>
        </Auth>
      </Space>

      <Table<AuditLog>
        rowKey="id"
        size="small"
        loading={loading}
        columns={columns}
        dataSource={rows}
        scroll={{ x: 1400 }}
        pagination={{
          current: query.page, pageSize: query.size, total, showSizeChanger: true,
          onChange: (page, size) => setQuery((q) => ({ ...q, page, size })),
        }}
      />
    </>
  );
}
