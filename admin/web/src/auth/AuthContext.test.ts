import { describe, expect, it } from 'vitest';
import { avatarUrl, isUnauthorized } from './AuthContext';

describe('avatarUrl', () => {
  it('有头像时拼版本号（否则换头像后浏览器一直吃旧缓存）', () => {
    expect(avatarUrl('/avatar/7', 3)).toBe('/avatar/7?v=3');
  });

  it('version 变化 → URL 跟着变', () => {
    expect(avatarUrl('/avatar/7', 3)).not.toBe(avatarUrl('/avatar/7', 4));
  });

  it('没头像回落看板宠物图，不带查询串', () => {
    expect(avatarUrl(undefined, 9)).toBe('/keeper-head.svg');
    expect(avatarUrl('', 9)).toBe('/keeper-head.svg');
  });
});

describe('isUnauthorized', () => {
  it('只有 401 算会话失效（会清 token 踢登录）', () => {
    expect(isUnauthorized({ response: { status: 401 } })).toBe(true);
  });

  it('断网 / 5xx 等其它失败不算，不能把人踢回登录', () => {
    expect(isUnauthorized(new Error('network'))).toBe(false);
    expect(isUnauthorized({ response: { status: 500 } })).toBe(false);
    expect(isUnauthorized({ response: { status: 403 } })).toBe(false);
    expect(isUnauthorized(null)).toBe(false);
  });
});
