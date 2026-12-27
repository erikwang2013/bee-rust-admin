import { useCallback, useEffect, useRef, useState, type ChangeEvent } from 'react';
import { App, Button, Form, Input, Modal, Popconfirm, Select, Space, Table, Tag, Typography } from 'antd';
import DeleteOutlined from '@ant-design/icons/es/icons/DeleteOutlined';
import PlusOutlined from '@ant-design/icons/es/icons/PlusOutlined';
import ReloadOutlined from '@ant-design/icons/es/icons/ReloadOutlined';
import UploadOutlined from '@ant-design/icons/es/icons/UploadOutlined';
import type { ColumnsType } from 'antd/es/table';
import { attachApi, uploadAttachment } from '../../../api/attach';
import { UploadError } from '../../../api/chunkedUpload';
import { noticeApi, type NoticeForm, type NoticeQuery } from '../../../api/notice';
import type { AttachmentRow, Notice, NoticeSummary } from '../../../api/types';
import Auth from '../../../auth/Auth';
import { useAuth } from '../../../auth/AuthContext';
import { useI18n } from '../../../i18n';
import { latestGuard } from './latest';

/** 公告配图（项 5 附件中心的第一个消费方）：白名单与头像同一套，只在编辑时可用（要先有 id） */
const IMG_ACCEPT = '.png,.jpg,.jpeg,.gif,.webp,.bmp';

export default function NoticePage() {
  const { message } = App.useApp();
  const { t, lang } = useI18n();
  /** 没有附件权限的人照样能编辑公告 —— 那时既不拉配图（会 403 弹提示）也不显示这一栏 */
  const { has } = useAuth();
  const canSeeImages = has('system:attach:list');
  const [form] = Form.useForm<Pick<NoticeForm, 'title' | 'content'>>();
  const fileRef = useRef<HTMLInputElement>(null);
  /** 列表 / 弹窗各自一条代际线：换查询、刷新、换篇、关闭时丢弃在途的旧响应 */
  const listGuard = useRef(latestGuard()).current;
  const editGuard = useRef(latestGuard()).current;
  const [query, setQuery] = useState<NoticeQuery>({ page: 1, size: 10 });
  const [rows, setRows] = useState<NoticeSummary[]>([]);
  const [total, setTotal] = useState(0);
  const [loading, setLoading] = useState(false);
  const [editing, setEditing] = useState<Notice | null>(null);
  const [modal, setModal] = useState(false);
  const [saving, setSaving] = useState(false);
  const [images, setImages] = useState<AttachmentRow[]>([]);
  const [uploading, setUploading] = useState(false);

  const statusOptions = [
    { value: 1, label: t('notice.published') },
    { value: 0, label: t('notice.draft') },
  ];
  const statusTag = (v: number) => (
    <Tag color={v === 1 ? 'green' : 'default'}>{v === 1 ? t('notice.published') : t('notice.draft')}</Tag>
  );

  const load = useCallback(async (q: NoticeQuery) => {
    const token = listGuard.begin();
    setLoading(true);
    try {
      const res = await noticeApi.list(q);
      // 换查询 / 手动刷新后，旧请求的响应不能盖掉新结果，loading 也只归最新那条管
      if (!listGuard.isCurrent(token)) return;
      setRows(res.list);
      setTotal(res.total);
    } finally {
      if (listGuard.isCurrent(token)) setLoading(false);
    }
  }, [listGuard]);

  useEffect(() => { void load(query); }, [query, load]);

  const openCreate = () => {
    editGuard.invalidate();
    setEditing(null);
    setImages([]);
    form.resetFields();
    setModal(true);
  };

  /** 列表只有摘要：打开编辑弹窗前先取全文，避免拿 undefined 把正文清空 */
  const openEdit = async (row: NoticeSummary) => {
    const token = editGuard.begin();
    let detail: Notice;
    try {
      detail = await noticeApi.detail(row.id);
    } catch {
      // 拦截器已提示，不打开半截弹窗
      return;
    }
    // 连点两行 / 期间切了新建：晚到的详情不许改写当前弹窗
    if (!editGuard.isCurrent(token)) return;
    setEditing(detail);
    setImages([]);
    form.setFieldsValue({ title: detail.title, content: detail.content });
    setModal(true);
    if (canSeeImages) void loadImages(detail.id, token);
  };

  /** 这篇公告已绑的配图。列表接口按 `entity_id` 收窄（不分页：配图不会有几十张） */
  const loadImages = async (id: string, token: number) => {
    const res = await attachApi.list({ entity_type: 'notice', entity_id: id, size: 100 });
    if (!editGuard.isCurrent(token)) return;
    setImages(res.list);
  };

  const onPickImage = async (e: ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    e.target.value = '';
    if (!file || !editing) return;
    const token = editGuard.begin();
    setUploading(true);
    try {
      const row = await uploadAttachment(file, { locale: lang === 'zh-CN' ? 'zh' : 'en' });
      // 传完立刻绑到这篇公告：绑已发布的公告后，所有登录用户都能看到这张图
      await attachApi.bind(row.id, { entity_type: 'notice', entity_id: editing.id, sort: images.length });
      message.success(t('attach.uploaded', { name: row.name }));
      await loadImages(editing.id, token);
    } catch (err) {
      if (err instanceof UploadError) message.error(err.message);
    } finally {
      setUploading(false);
    }
  };

  const removeImage = async (row: AttachmentRow) => {
    const token = editGuard.begin();
    await attachApi.remove(row.id);
    message.success(t('common.deleted'));
    if (editing) await loadImages(editing.id, token);
  };

  /** 新建一律先落草稿（发布是列表上的独立动作）；编辑保留原状态，后端对已发布的不会重复盖章 */
  const submit = async () => {
    if (saving) return;
    let v: Pick<NoticeForm, 'title' | 'content'>;
    try {
      v = await form.validateFields();
    } catch {
      return;
    }
    const body: NoticeForm = { ...v, status: editing ? editing.status : 0 };
    setSaving(true);
    try {
      if (editing) {
        await noticeApi.update(editing.id, body);
        message.success(t('common.saved'));
      } else {
        await noticeApi.create(body);
        message.success(t('notice.saved_as_draft'));
      }
      setModal(false);
      editGuard.invalidate();
      void load(query);
    } catch {
      // 拦截器已提示，保留弹窗可重试
    } finally {
      setSaving(false);
    }
  };

  const setStatus = async (row: NoticeSummary, status: number) => {
    await noticeApi.setStatus(row.id, status);
    message.success(status === 1 ? t('notice.published') : t('notice.unpublish_done'));
    void load(query);
  };

  const remove = async (row: NoticeSummary) => {
    await noticeApi.remove(row.id);
    message.success(t('common.deleted'));
    void load(query);
  };

  const columns: ColumnsType<NoticeSummary> = [
    { title: t('field.id'), dataIndex: 'id', width: 70 },
    { title: t('field.title'), dataIndex: 'title' },
    { title: t('field.status'), dataIndex: 'status', width: 90, render: statusTag },
    {
      title: t('field.published_at'), dataIndex: 'published_at', width: 170,
      // 取消发布不清 published_at（留痕：曾发布过），所以草稿行也可能有值
      render: (v: string | null) => v || '-',
    },
    { title: t('field.updated_at'), dataIndex: 'updated_at', width: 170 },
    {
      title: t('common.actions'), width: 200, fixed: 'right',
      render: (_, row) => (
        <Space>
          <Auth code="system:notice:edit">
            <Button size="small" type="link" onClick={() => void openEdit(row)}>{t('common.edit')}</Button>
          </Auth>
          {row.status === 1 ? (
            <Auth code="system:notice:edit">
              <Popconfirm
                title={t('notice.unpublish_confirm')}
                okText={t('notice.unpublish')}
                onConfirm={() => void setStatus(row, 0)}
              >
                <Button size="small" type="link">{t('notice.unpublish')}</Button>
              </Popconfirm>
            </Auth>
          ) : (
            <Auth code="system:notice:edit">
              <Button size="small" type="link" onClick={() => void setStatus(row, 1)}>{t('notice.publish')}</Button>
            </Auth>
          )}
          <Auth code="system:notice:remove">
            <Popconfirm
              title={t('notice.delete_confirm', { title: row.title })}
              description={t('notice.delete_desc')}
              okText={t('common.delete')}
              okButtonProps={{ danger: true }}
              onConfirm={() => void remove(row)}
            >
              <Button size="small" type="link" danger>{t('common.delete')}</Button>
            </Popconfirm>
          </Auth>
        </Space>
      ),
    },
  ];

  return (
    <>
      <Space style={{ marginBottom: 12 }} wrap>
        <Input.Search
          placeholder={t('field.title')} allowClear style={{ width: 200 }}
          onSearch={(v) => setQuery((q) => ({ ...q, title: v || undefined, page: 1 }))}
        />
        <Select
          placeholder={t('field.status')} allowClear style={{ width: 120 }}
          options={statusOptions}
          onChange={(v) => setQuery((q) => ({ ...q, status: v, page: 1 }))}
        />
        <Button icon={<ReloadOutlined />} onClick={() => void load(query)}>{t('common.refresh')}</Button>
        <Auth code="system:notice:add">
          <Button type="primary" icon={<PlusOutlined />} onClick={openCreate}>{t('common.add')}</Button>
        </Auth>
      </Space>
      <Typography.Paragraph type="secondary" style={{ marginBottom: 12 }}>
        {t('notice.hint')}
      </Typography.Paragraph>

      <Table<NoticeSummary>
        rowKey="id"
        size="small"
        loading={loading}
        columns={columns}
        dataSource={rows}
        scroll={{ x: 1000 }}
        pagination={{
          current: query.page, pageSize: query.size, total, showSizeChanger: true,
          onChange: (page, size) => setQuery((q) => ({ ...q, page, size })),
        }}
      />

      <Modal
        title={editing ? t('notice.edit_title', { title: editing.title }) : t('notice.create_title')}
        open={modal}
        onCancel={() => { editGuard.invalidate(); setModal(false); }}
        onOk={() => void submit()}
        confirmLoading={saving}
        destroyOnHidden
        width={640}
      >
        <Form form={form} labelCol={{ span: 4 }} wrapperCol={{ span: 19 }}>
          <Form.Item
            name="title" label={t('field.title')}
            rules={[
              { required: true, whitespace: true, message: t('validate.required', { field: t('field.title') }) },
              { max: 128, message: t('notice.title_max') },
            ]}
          >
            <Input maxLength={128} />
          </Form.Item>
          <Form.Item
            name="content" label={t('field.content')}
            rules={[{ required: true, whitespace: true, message: t('validate.required', { field: t('field.content') }) }]}
          >
            <Input.TextArea rows={10} placeholder={t('notice.content_placeholder')} />
          </Form.Item>
          <Form.Item label={t('notice.images')}>
            {!canSeeImages ? (
              <Typography.Text type="secondary">{t('notice.image_no_perm')}</Typography.Text>
            ) : editing ? (
              <Space orientation="vertical" style={{ width: '100%' }}>
                <Space wrap>
                  {/* 两个码都要：传完立刻 bind（system:attach:edit），只有 add 的账号点下去会留下没绑定的孤儿附件 */}
                  <Auth code="system:attach:edit">
                    <Auth code="system:attach:add">
                      <Button icon={<UploadOutlined />} loading={uploading} onClick={() => fileRef.current?.click()}>
                        {t('notice.image_upload')}
                      </Button>
                    </Auth>
                  </Auth>
                  <input ref={fileRef} type="file" accept={IMG_ACCEPT} hidden onChange={(e) => void onPickImage(e)} />
                </Space>
                {images.map((img) => (
                  <Space key={img.id} size={2}>
                    <Button
                      type="link" size="small" style={{ padding: 0 }}
                      onClick={() => void attachApi.download(img)}
                    >
                      {img.name}
                    </Button>
                    <Auth code="system:attach:remove">
                      <Popconfirm
                        title={t('attach.delete_confirm', { name: img.name })}
                        onConfirm={() => void removeImage(img)}
                      >
                        <Button type="link" size="small" danger icon={<DeleteOutlined />} />
                      </Popconfirm>
                    </Auth>
                  </Space>
                ))}
                <Typography.Text type="secondary">{t('notice.image_hint')}</Typography.Text>
              </Space>
            ) : (
              <Typography.Text type="secondary">{t('notice.image_need_save')}</Typography.Text>
            )}
          </Form.Item>
        </Form>
      </Modal>
    </>
  );
}
