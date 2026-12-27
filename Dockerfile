# BRA 后端镜像（bee_admin）
#
# 构建（在仓库根目录执行）：
#   docker build -t bra-backend .
# 运行（必须挂载配置文件，否则启动时读不到 app.conf 会直接退出）：
#   docker run -d --name bra -p 8080:8080 \
#     --user "$(id -u):$(id -g)" \
#     -v "$PWD/admin/conf/app.conf:/app/conf/app.conf:ro" \
#     -e BEE_ADMIN_DB_DSN='mysql://user:pass@host:3306/bee_admin' \
#     -e BEE_ADMIN_HTTP_ADDR=0.0.0.0:8080 \
#     bra-backend
# 注意 --user：app.conf 通常是 600 权限，用镜像默认的非 root 用户（uid 10001）
# 会读不到配置。以宿主机文件属主身份运行即可（compose 里对应 APP_UID/APP_GID）。
#
# 说明：
#   - 配置文件里的 [db] dsn 会被 BEE_ADMIN_DB_DSN 覆盖（容器里指向 MySQL 服务名更自然）
#   - [jwt] secret 与 [seed] initial_admin_password 仍从挂载的 app.conf 读取

# ── 构建阶段 ───────────────────────────────────────────────
# 注意：构建阶段与运行阶段必须是同一个 Debian 版本（这里是 trixie / Debian 13），
# 否则容器内 glibc 版本低于编译时所用版本，二进制一启动就报 GLIBC_x.xx not found。
FROM rust:1.99.0-slim AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock rustfmt.toml ./
COPY crates ./crates
COPY admin/Cargo.toml ./admin/Cargo.toml
# build.rs 注入 BEE_ADMIN_VERSION（src/main.rs 用 env! 读它）：漏了这份源码构建会编译失败
COPY admin/build.rs ./admin/build.rs
COPY admin/src ./admin/src
# admin 的 dev-dependency（集成测试用的 sqlx MySQL 替身）：workspace 成员 + 路径依赖，
# cargo 解析清单时需要它（release 构建不会编译 dev-dependency）
COPY admin/tests-support ./admin/tests-support
# workspace 的 members 里包含示例 crate，cargo 解析清单时需要它（不会编译它）
COPY examples ./examples
# 说明：这里刻意不用 BuildKit 的 RUN --mount=type=cache（CI 上会更快，但旧版
# legacy builder 不支持该语法）。需要更快重复构建时，把本行换成：
#   RUN --mount=type=cache,target=/usr/local/cargo/registry \
#       --mount=type=cache,target=/src/target \
#       cargo build --release -p bee_admin && cp /src/target/release/bee_admin /src/bee_admin.release
RUN cargo build --release -p bee_admin \
    && cp /src/target/release/bee_admin /src/bee_admin.release

# ── 运行阶段 ───────────────────────────────────────────────
# 与构建阶段同为 Debian 13（trixie）；有 trixie-slim 时可换成更小的镜像
FROM debian:13
# libgomp1：release 二进制链接了 OpenMP 运行时（libgomp.so.1），slim 基础镜像不自带
# mariadb-client：内置 db_backup 任务要调 mysqldump（admin/src/backup.rs），基础镜像没有
RUN apt-get update \
    && apt-get install -y --no-install-recommends libgomp1 ca-certificates mariadb-client \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -r -u 10001 -m app

# 工作目录 /home：头像落盘根 [app] upload_dir=uploads 是相对路径，基准就是 WORKDIR
WORKDIR /home
# 预置这个落盘根（1777，同 /tmp 的语义）：后端启动时要 eager 建它下面的 avatar/，
# 建不出来直接退出；容器以「宿主配置文件属主」的身份跑（compose 的 APP_UID，任意
# uid），镜像里没法预知是谁 —— 所以给任何 uid 都能写。
RUN install -d -m 1777 /home/uploads

COPY --from=builder /src/bee_admin.release /app/bee_admin
COPY admin/conf/app.conf.example /app/conf/app.conf.example

ENV BEE_ADMIN_CONF=/app/conf/app.conf
EXPOSE 8080
USER app
CMD ["/app/bee_admin"]
