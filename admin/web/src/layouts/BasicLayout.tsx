import { useEffect, useMemo, useState } from 'react';
import { Avatar, Breadcrumb, Button, Dropdown, Grid, Layout, Menu, Space, theme, type MenuProps } from 'antd';
import LogoutOutlined from '@ant-design/icons/es/icons/LogoutOutlined';
import MenuOutlined from '@ant-design/icons/es/icons/MenuOutlined';
import UserOutlined from '@ant-design/icons/es/icons/UserOutlined';
import { Outlet, useLocation, useNavigate } from 'react-router';
import { menuIcon } from '../icons';
import { avatarUrl, useAuth } from '../auth/AuthContext';
import { ThemeToggle } from '../theme';
import { LanguageToggle, useI18n } from '../i18n';
import NoticeBell from './NoticeBell';
import SiteInfo from '../SiteInfo';
import type { MenuNode } from '../api/types';

const { Header, Sider, Content } = Layout;

type MenuItems = NonNullable<MenuProps['items']>;

function toItems(nodes: MenuNode[]): MenuItems {
  return nodes.map((n) => {
    const Icon = menuIcon(n.icon);
    const key = n.path || String(n.id);
    const kids = n.children?.length ? toItems(n.children) : undefined;
    // 有子节点走 SubMenuType（children 必填），否则平铺为 MenuItemType
    return kids
      ? { key, icon: <Icon />, label: n.name, children: kids }
      : { key, icon: <Icon />, label: n.name };
  });
}

/** key → 菜单名，用于面包屑。 */
function flatten(nodes: MenuNode[], map: Record<string, string> = {}) {
  for (const n of nodes) {
    if (n.path) map[n.path] = n.name;
    if (n.children) flatten(n.children, map);
  }
  return map;
}

export default function BasicLayout() {
  const { user, menus, logout, version } = useAuth();
  const nav = useNavigate();
  const loc = useLocation();
  const [collapsed, setCollapsed] = useState(false);
  const { token } = theme.useToken();
  const { t } = useI18n();
  const screens = Grid.useBreakpoint();
  const narrow = screens.md === false;
  const showName = screens.sm !== false;

  // 窄屏换路由后收起侧栏，避免遮住新页面
  useEffect(() => { if (narrow) setCollapsed(true); }, [loc.pathname, narrow]);

  const items = useMemo(() => toItems(menus), [menus]);
  const names = useMemo(() => flatten(menus), [menus]);
  const crumbs = useMemo(() => {
    const parts = loc.pathname.split('/').filter(Boolean);
    const out: string[] = [];
    let acc = '';
    for (const p of parts) {
      acc += `/${p}`;
      out.push(names[acc] ?? p);
    }
    return out;
  }, [loc.pathname, names]);

  const userMenu = {
    items: [
      { key: 'profile', icon: <UserOutlined />, label: t('profile.title') },
      { type: 'divider' as const },
      { key: 'logout', icon: <LogoutOutlined />, label: t('layout.logout') },
    ],
    onClick: async ({ key }: { key: string }) => {
      if (key === 'profile') nav('/profile');
      if (key === 'logout') {
        await logout();
        nav('/login', { replace: true });
      }
    },
  };

  return (
    <Layout style={{ minHeight: '100vh' }}>
      {narrow && !collapsed && (
        <div
          aria-hidden
          onClick={() => setCollapsed(true)}
          style={{ position: 'fixed', inset: 0, background: 'rgba(0,0,0,0.45)', zIndex: 99 }}
        />
      )}
      <Sider
        collapsible
        collapsed={collapsed}
        onCollapse={setCollapsed}
        theme="dark"
        width={220}
        breakpoint="md"
        collapsedWidth={narrow ? 0 : 80}
        trigger={narrow ? null : undefined}
        style={narrow ? { position: 'fixed', left: 0, top: 0, height: '100vh', zIndex: 100 } : undefined}
      >
        {/* flex 列撑满：logo / 菜单 / 底部站点信息（SiteInfo 的 marginTop:auto 把它压到底） */}
        <div style={{ display: 'flex', flexDirection: 'column', height: '100%' }}>
          <div style={{ height: 48, margin: 12, display: 'flex', alignItems: 'center', justifyContent: 'center', gap: 8 }}>
            <span style={{ display: 'inline-flex', background: '#fff', borderRadius: '50%', padding: 2 }}>
              <img src="/keeper-head.svg" alt={t('common.mascot_alt')} width={collapsed ? 30 : 26} height={collapsed ? 30 : 26} />
            </span>
            {!collapsed && <span style={{ color: '#fff', fontWeight: 600 }}>{t('layout.app_name')}</span>}
          </div>
          <Menu
            theme="dark"
            mode="inline"
            items={items}
            selectedKeys={[loc.pathname]}
            defaultOpenKeys={['/' + (loc.pathname.split('/')[1] ?? '')]}
            onClick={({ key }) => { if (String(key).startsWith('/')) nav(String(key)); }}
          />
          {!collapsed && <SiteInfo compact />}
        </div>
      </Sider>
      <Layout>
        <Header
          style={{
            background: token.colorBgContainer,
            padding: narrow ? '0 8px' : '0 16px',
            display: 'flex',
            justifyContent: 'space-between',
            alignItems: 'center',
            gap: 8,
          }}
        >
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, minWidth: 0 }}>
            {narrow && (
              <Button
                type="text"
                icon={<MenuOutlined />}
                aria-label={t('layout.menu_toggle')}
                aria-expanded={!collapsed}
                onClick={() => setCollapsed((c) => !c)}
              />
            )}
            {!narrow && <Breadcrumb items={crumbs.map((c) => ({ title: c }))} />}
          </div>
          <Space size={narrow ? 8 : 16}>
            <LanguageToggle />
            <ThemeToggle />
            <NoticeBell />
            <Dropdown menu={userMenu} trigger={['click']}>
              <Button
                type="text"
                aria-label={t('layout.user_menu')}
                style={{ height: 'auto', padding: narrow ? 0 : undefined, display: 'inline-flex', alignItems: 'center' }}
              >
                <Avatar
                  size="small"
                  src={avatarUrl(user?.avatar, version)}
                  // 头像 URL 失效时（换机器/恢复备份丢了 uploads 目录）回落到阿守，而不是一个灰圆点
                  icon={<img src="/keeper-head.svg" alt="" width={22} height={22} />}
                />
                {showName && <span style={{ marginLeft: 8 }}>{user?.nickname || user?.username}</span>}
              </Button>
            </Dropdown>
          </Space>
        </Header>
        <Content style={{ margin: narrow ? 8 : 16 }}>
          <Outlet />
        </Content>
      </Layout>
    </Layout>
  );
}
