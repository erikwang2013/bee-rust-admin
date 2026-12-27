import { useId, useRef, useState } from 'react';
import { Button, Space, Typography, theme } from 'antd';
import ReloadOutlined from '@ant-design/icons/es/icons/ReloadOutlined';
import UndoOutlined from '@ant-design/icons/es/icons/UndoOutlined';
import type { CaptchaAnswer, CaptchaData } from '../../api/types';
import { useI18n } from '../../i18n';
import {
  appendKeyboardTrail,
  arrowDelta,
  clamp,
  clickAnswer,
  rotateAnswer,
  sliderAnswerWithTrail,
  toImagePoint,
  toTrail,
  type KeyboardTrail,
  type RawTrailSample,
} from './captcha';

interface Props {
  data: CaptchaData;
  /** 交互完成时回调（未完成传 null），登录页把它拼进登录体；
   *  父组件换验证码时用 `key={data.key}` 重挂本组件，内部状态随之清零。 */
  onAnswer: (a: CaptchaAnswer | null) => void;
  /** 换一张 */
  onRefresh: () => void;
}

/** 归一化到 (-180, 180]，避免拖几圈后角度无限增大。 */
function wrapDeg(deg: number): number {
  return (((deg + 180) % 360) + 360) % 360 - 180;
}

/**
 * 图形验证码交互区（poster-rust 的三种类型）。
 *
 * 坐标口径见 `./captcha.ts` 的模块注释：图片按**原始像素**交互，界面缩放
 * （窄屏 max-width 生效时）靠 `scale` 换算回去。三种类型也都支持键盘完成。
 */
export default function CaptchaBox({ data, onAnswer, onRefresh }: Props) {
  const { t } = useI18n();
  const { token } = theme.useToken();
  const kbId = useId();
  const imgRef = useRef<HTMLImageElement>(null);
  const [scale, setScale] = useState(1);
  /** 最新值放 ref：指针抬起要用的值不能等 React 的下一次渲染 */
  const xRef = useRef(0);
  const degRef = useRef(0);
  /** `trail`：本次拖拽的原始采样（坐标 + 时间戳），抬起时换算成插件要的轨迹。 */
  const drag = useRef<{ px: number; x: number; trail: RawTrailSample[] } | null>(null);
  const rot = useRef<{ start: number; deg: number } | null>(null);
  const kbTrail = useRef<KeyboardTrail | null>(null);

  const [x, setX] = useState(0);
  const [deg, setDeg] = useState(0);
  const [points, setPoints] = useState<[number, number][]>([]);
  /** click 的键盘光标（图片像素坐标）；加载后落在图中心 */
  const [cursor, setCursor] = useState<[number, number] | null>(null);
  const [focused, setFocused] = useState<'image' | 'piece' | null>(null);

  const targets = data.extra.texts ?? [];
  const maxX = (imgRef.current?.naturalWidth ?? 300) - (data.extra.puzzle_w ?? 50);
  const natural = () => ({
    width: imgRef.current?.naturalWidth ?? 300,
    height: imgRef.current?.naturalHeight ?? 200,
  });

  /** 图片的显示尺寸 ÷ 原始尺寸：原尺寸显示时为 1，窄屏被 max-width 压过才小于 1。 */
  const onLoad = (el: HTMLImageElement) => {
    setScale(el.clientWidth / el.naturalWidth || 1);
    setCursor((c) => c ?? [Math.round(el.naturalWidth / 2), Math.round(el.naturalHeight / 2)]);
  };

  // ── 滑块：拖动拼图块 ────────────────────────────────
  // 拖拽过程顺手录轨迹（起点在按下、末点在抬起，`t` 用 performance.now()）：
  // 后端 `[auth] captcha_trajectory` 开着时插件要这份轨迹判「像不像人」。
  const onPieceDown = (e: React.PointerEvent<HTMLImageElement>) => {
    kbTrail.current = null;
    drag.current = { px: e.clientX, x: xRef.current, trail: [[e.clientX, e.clientY, performance.now()]] };
    e.currentTarget.setPointerCapture(e.pointerId);
  };
  const onPieceMove = (e: React.PointerEvent<HTMLImageElement>) => {
    const d = drag.current;
    if (!d) return;
    d.trail.push([e.clientX, e.clientY, performance.now()]);
    const next = clamp(d.x + (e.clientX - d.px) / scale, 0, maxX);
    xRef.current = next;
    setX(next);
  };
  const onPieceUp = (e: React.PointerEvent<HTMLImageElement>) => {
    const d = drag.current;
    if (!d) return;
    drag.current = null;
    // 轨迹照常上报（开关关着时插件直接放行），一条码路。换算口径见 captcha.ts 的 toTrail。
    // 注意轨迹记的是**指针在图上划过的位置**，不是被夹在 [0, maxX] 里的拼图块 x：
    // 后者是人手轨迹经过夹取后的样子，拿它算线性度会把「甩出去」抹平。
    const im = imgRef.current;
    const trail = im
      ? toTrail(
          [...d.trail, [e.clientX, e.clientY, performance.now()] as RawTrailSample],
          im.getBoundingClientRect(),
          { width: im.naturalWidth, height: im.naturalHeight },
        )
      : [];
    onAnswer(sliderAnswerWithTrail(xRef.current, trail));
  };
  const onPieceKeyDown = (e: React.KeyboardEvent<HTMLImageElement>) => {
    const step = e.shiftKey ? 1 : 5;
    let next: number;
    if (e.key === 'Home') next = 0;
    else if (e.key === 'End') next = Math.max(maxX, 0);
    else {
      const d = e.key === 'ArrowLeft' ? -step : e.key === 'ArrowRight' ? step : null;
      if (d === null) return;
      next = clamp(xRef.current + d, 0, maxX);
    }
    e.preventDefault();
    const prev = xRef.current;
    xRef.current = next;
    setX(next);
    // 键盘也按真实按键时间记录轨迹（trajectory 开启时插件要求 ≥4 点 / 300ms）
    const trail = appendKeyboardTrail(kbTrail.current, prev, next, performance.now());
    kbTrail.current = trail;
    onAnswer(sliderAnswerWithTrail(next, trail.points));
  };

  // ── 旋转：拖动图片 ──────────────────────────────────
  /** 指针相对图片中心的角度（屏幕坐标 y 向下，顺时针增大 —— 与 CSS rotate 同向）。 */
  const angleAt = (e: React.PointerEvent<HTMLImageElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    return (Math.atan2(e.clientY - (r.top + r.height / 2), e.clientX - (r.left + r.width / 2)) * 180) / Math.PI;
  };
  const onRotDown = (e: React.PointerEvent<HTMLImageElement>) => {
    rot.current = { start: angleAt(e), deg: degRef.current };
    e.currentTarget.setPointerCapture(e.pointerId);
  };
  const onRotMove = (e: React.PointerEvent<HTMLImageElement>) => {
    const r = rot.current;
    if (!r) return;
    const next = wrapDeg(r.deg + (angleAt(e) - r.start));
    degRef.current = next;
    setDeg(next);
  };
  const onRotUp = () => {
    if (!rot.current) return;
    rot.current = null;
    onAnswer(rotateAnswer(degRef.current));
  };
  const onRotKeyDown = (e: React.KeyboardEvent<HTMLImageElement>) => {
    const step = e.shiftKey ? 1 : 5;
    const d = e.key === 'ArrowLeft' ? -step : e.key === 'ArrowRight' ? step : null;
    if (d === null) return;
    e.preventDefault();
    const next = wrapDeg(degRef.current + d);
    degRef.current = next;
    setDeg(next);
    onAnswer(rotateAnswer(next));
  };

  // ── 点击：按提示顺序点图 ────────────────────────────
  const addPoint = (px: number, py: number) => {
    if (points.length >= targets.length) return; // 点够了就停，多出来的点击会白费一次尝试
    const next: [number, number][] = [...points, [px, py]];
    setPoints(next);
    onAnswer(clickAnswer(next, targets.length));
  };
  const onImageDown = (e: React.PointerEvent<HTMLImageElement>) => {
    const im = e.currentTarget;
    addPoint(...toImagePoint(e.clientX, e.clientY, im.getBoundingClientRect(), {
      width: im.naturalWidth,
      height: im.naturalHeight,
    }));
  };
  const onImageKeyDown = (e: React.KeyboardEvent<HTMLImageElement>) => {
    const { width: w, height: h } = natural();
    const cur = cursor ?? [w / 2, h / 2];
    if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      addPoint(cur[0], cur[1]);
      return;
    }
    const step = e.shiftKey ? 4 : 12;
    const d = arrowDelta(e.key, step);
    if (d === null) return;
    e.preventDefault();
    const horizontal = e.key === 'ArrowLeft' || e.key === 'ArrowRight';
    setCursor([
      clamp(cur[0] + (horizontal ? d : 0), 0, w),
      clamp(cur[1] + (horizontal ? 0 : d), 0, h),
    ]);
  };

  const box: React.CSSProperties = {
    position: 'relative',
    display: 'inline-block',
    lineHeight: 0,
    border: `1px solid ${token.colorBorderSecondary}`,
    borderRadius: token.borderRadius,
    overflow: 'hidden',
    userSelect: 'none',
    touchAction: 'none', // 触屏拖动时别把页面一起滚了
  };
  // click / slider 的图是背景，指针事件挂它上面；rotate 的图要跟着转，单独一份样式
  const baseImg: React.CSSProperties = { display: 'block', maxWidth: '100%' };
  const focusOutline = (which: 'image' | 'piece'): React.CSSProperties => ({
    outline: focused === which ? `2px solid ${token.colorPrimary}` : undefined,
    outlineOffset: 2,
  });

  const hint =
    data.type === 'click'
      ? t('login.captcha_click_hint')
      : data.type === 'rotate'
        ? t('login.captcha_rotate_hint')
        : t('login.captcha_slider_hint');

  return (
    <Space orientation="vertical" size={6} style={{ width: '100%' }}>
      <Typography.Text type="secondary" style={{ fontSize: 12 }}>
        {hint}
      </Typography.Text>
      <span id={kbId} style={{ position: 'absolute', width: 1, height: 1, overflow: 'hidden', clip: 'rect(0 0 0 0)', whiteSpace: 'nowrap' }}>
        {t('login.captcha_keyboard_hint')}
      </span>

      {data.type === 'click' && (
        <Space size={4} wrap style={{ rowGap: 4 }}>
          {targets.map((tg) => (
            <span
              key={tg.order}
              style={{
                padding: '0 6px',
                border: `1px solid ${token.colorBorderSecondary}`,
                borderRadius: token.borderRadiusSM,
                fontSize: 13,
                lineHeight: '20px',
              }}
            >
              {tg.order}.{' '}
              {tg.thumb ? <img src={tg.thumb} alt="" height={16} style={{ verticalAlign: '-3px' }} /> : tg.text}
            </span>
          ))}
        </Space>
      )}

      <div style={box}>
        {data.type === 'rotate' ? (
          <img
            ref={imgRef}
            src={data.image}
            alt={hint}
            draggable={false}
            tabIndex={0}
            role="slider"
            aria-label={hint}
            aria-describedby={kbId}
            aria-valuemin={-180}
            aria-valuemax={180}
            aria-valuenow={Math.round(deg)}
            onLoad={(e) => onLoad(e.currentTarget)}
            onPointerDown={onRotDown}
            onPointerMove={onRotMove}
            onPointerUp={onRotUp}
            onPointerCancel={onRotUp}
            onKeyDown={onRotKeyDown}
            onFocus={() => setFocused('image')}
            onBlur={() => setFocused(null)}
            style={{ ...baseImg, ...focusOutline('image'), transform: `rotate(${deg}deg)`, cursor: 'grab' }}
          />
        ) : (
          <img
            ref={imgRef}
            src={data.image}
            alt={hint}
            draggable={false}
            tabIndex={data.type === 'click' ? 0 : undefined}
            role={data.type === 'click' ? 'application' : undefined}
            aria-label={data.type === 'click' ? hint : undefined}
            aria-describedby={data.type === 'click' ? kbId : undefined}
            onLoad={(e) => onLoad(e.currentTarget)}
            onPointerDown={data.type === 'click' ? onImageDown : undefined}
            onKeyDown={data.type === 'click' ? onImageKeyDown : undefined}
            onFocus={data.type === 'click' ? () => setFocused('image') : undefined}
            onBlur={data.type === 'click' ? () => setFocused(null) : undefined}
            style={{
              ...baseImg,
              ...(data.type === 'click' ? focusOutline('image') : {}),
              cursor: data.type === 'click' ? 'crosshair' : 'default',
            }}
          />
        )}

        {data.type === 'slider' && data.extra.puzzle && (
          <img
            src={data.extra.puzzle}
            alt={hint}
            draggable={false}
            tabIndex={0}
            role="slider"
            aria-label={hint}
            aria-describedby={kbId}
            aria-valuemin={0}
            aria-valuemax={Math.round(Math.max(maxX, 0))}
            aria-valuenow={Math.round(x)}
            onPointerDown={onPieceDown}
            onPointerMove={onPieceMove}
            onPointerUp={onPieceUp}
            onPointerCancel={onPieceUp}
            onKeyDown={onPieceKeyDown}
            onFocus={() => setFocused('piece')}
            onBlur={() => { setFocused(null); kbTrail.current = null; }}
            style={{
              position: 'absolute',
              left: x * scale,
              top: '50%',
              transform: 'translateY(-50%)',
              cursor: 'ew-resize',
              ...focusOutline('piece'),
            }}
          />
        )}

        {data.type === 'click' &&
          points.map(([px, py], i) => (
            <span
              key={`${px}-${py}-${i}`}
              style={{
                position: 'absolute',
                left: px * scale - 9,
                top: py * scale - 9,
                width: 18,
                height: 18,
                borderRadius: '50%',
                background: token.colorPrimary,
                color: token.colorTextLightSolid,
                fontSize: 12,
                lineHeight: '18px',
                textAlign: 'center',
                pointerEvents: 'none',
              }}
            >
              {i + 1}
            </span>
          ))}

        {data.type === 'click' && focused === 'image' && cursor && (
          <span
            aria-hidden
            style={{
              position: 'absolute',
              left: cursor[0] * scale - 9,
              top: cursor[1] * scale - 9,
              width: 18,
              height: 18,
              border: `2px dashed ${token.colorPrimary}`,
              borderRadius: '50%',
              boxSizing: 'border-box',
              pointerEvents: 'none',
            }}
          />
        )}
      </div>

      <Space size={8}>
        <Button size="small" icon={<ReloadOutlined />} onClick={onRefresh}>
          {t('login.captcha_refresh')}
        </Button>
        {data.type === 'click' && points.length > 0 && (
          <Button
            size="small"
            icon={<UndoOutlined />}
            onClick={() => {
              const next = points.slice(0, -1);
              setPoints(next);
              onAnswer(clickAnswer(next, targets.length));
            }}
          >
            {t('login.captcha_undo')}
          </Button>
        )}
      </Space>
    </Space>
  );
}
