#!/usr/bin/env bash
# Replace a running v2node with the Rust build, in one command:
#   bash <(curl -Ls https://raw.githubusercontent.com/Duyvj/v2node/main/script/install-rust.sh)
# Roll back to the version that ran before:
#   bash <(curl -Ls https://raw.githubusercontent.com/Duyvj/v2node/main/script/install-rust.sh) rollback
#
# Keeps /etc/v2node/config.json and the systemd unit as they are. Backs up the old
# binary first; if the new one does not come up healthy, puts the old one back.
# Env: V2NODE_RUST_TAG (release tag, default v1.2.1), V2NODE_RUST_REPO (default Duyvj/v2node).
set -u

REPO="${V2NODE_RUST_REPO:-Duyvj/v2node}"
TAG="${V2NODE_RUST_TAG:-v1.2.1}"
BACKUP_ROOT=~root/v2node-backups
FILES=(v2node v2node-core v2node-core-rs geoip.dat geosite.dat)
WAIT=30

red() { printf '\033[31m%s\033[0m\n' "$*"; }
green() { printf '\033[32m%s\033[0m\n' "$*"; }
info() { printf '==> %s\n' "$*"; }
die() { red "LỖI: $*"; exit 1; }

[ "$(id -u)" = 0 ] || die "cần chạy bằng root"
command -v systemctl >/dev/null || die "máy không có systemd"
systemctl cat v2node >/dev/null 2>&1 || die "không thấy dịch vụ v2node (chưa cài v2node?)"

# Install dir from the unit's ExecStart, as install.sh writes it.
EXEC=$(systemctl show -p ExecStart --value v2node | sed -n 's/.*path=\([^ ;]*\).*/\1/p')
[ -n "$EXEC" ] || EXEC=/usr/local/v2node/v2node
DIR=$(dirname "$EXEC")
[ -d "$DIR" ] || die "không thấy $DIR"

rollback() {
    local b="${1:-$(ls -1d "$BACKUP_ROOT"/* 2>/dev/null | tail -1)}"
    [ -n "$b" ] && [ -f "$b/v2node" ] || die "không có bản sao lưu nào trong $BACKUP_ROOT"
    info "khôi phục bản cũ từ $b"
    systemctl stop v2node || die "không dừng được dịch vụ"
    local f
    for f in "${FILES[@]}"; do
        # Older backups did not manage geo files.
        if [[ "$f" == *.dat && ! -e "$b/.with-geo" ]]; then continue; fi
        rm -f -- "$DIR/$f" || die "không xóa được $DIR/$f"
        if [ -e "$b/$f" ] || [ -L "$b/$f" ]; then
            cp -a -- "$b/$f" "$DIR/$f" || die "không khôi phục được $f"
        fi
    done
    systemctl reset-failed v2node 2>/dev/null
    systemctl start v2node
    sleep 5
    if systemctl is-active -q v2node; then
        green "đã quay lại bản cũ: $("$DIR/v2node" version 2>/dev/null | head -1)"
    else
        red "bản cũ cũng không chạy, xem: journalctl -u v2node -n 50"
        exit 1
    fi
}

if [ "${1:-}" = rollback ]; then rollback "${2:-}"; exit 0; fi
[ -x "$DIR/v2node" ] || die "không thấy $DIR/v2node"

case "$(uname -m)" in
    x86_64|amd64|x64) ARCH=64 ;;
    aarch64|arm64) ARCH=arm64-v8a ;;
    *) die "bản Rust hiện chỉ có cho Linux x86_64 và arm64 (máy này: $(uname -m))" ;;
esac
command -v curl >/dev/null || die "cần curl"
command -v sha256sum >/dev/null || die "cần sha256sum"
if ! command -v unzip >/dev/null; then
    (apt-get install -y unzip || yum install -y unzip || apk add unzip) >/dev/null 2>&1
    command -v unzip >/dev/null || die "cần unzip"
fi

info "tải $REPO@$TAG"
TMP=$(mktemp -d) || die "không tạo được thư mục tạm"
trap 'rm -rf "$TMP"' EXIT
BASE="https://github.com/$REPO/releases/download/$TAG"
ZIP="v2node-linux-$ARCH.zip"
for f in "$ZIP" "$ZIP.dgst"; do
    curl -fsSL --retry 3 -o "$TMP/$f" "$BASE/$f" || die "tải $f thất bại"
done
WANT=$(sed -n 's/^SHA2-256= *//p' "$TMP/$ZIP.dgst" | tr -d '\r ')
[ -n "$WANT" ] && [ "$WANT" = "$(sha256sum "$TMP/$ZIP" | cut -d' ' -f1)" ] || die "checksum sai, không cài"
ASSETS=(v2node v2node-core-rs geoip.dat geosite.dat)
unzip -q -o "$TMP/$ZIP" "${ASSETS[@]}" -d "$TMP" || die "giải nén thất bại"
chmod 755 "$TMP/v2node" "$TMP/v2node-core-rs" || die "không cấp được quyền chạy"
"$TMP/v2node" version >/dev/null 2>&1 || die "file tải về không chạy được trên máy này"

CONF=$(systemctl show -p ExecStart --value v2node | grep -o -- '-c[= ][^ ;]*' | head -1 | sed 's/^-c[= ]//')
CONF="${CONF:-/etc/v2node/config.json}"
[ -f "$CONF" ] || die "không thấy file config $CONF"

if ! systemctl is-active -q v2node && [ "${V2NODE_RUST_FORCE:-}" != 1 ]; then
    die "v2node hiện không chạy (systemctl status v2node): sửa bản cũ trước, hoặc chạy lại với V2NODE_RUST_FORCE=1"
fi

same=1
for f in "${ASSETS[@]}"; do
    cmp -s "$TMP/$f" "$DIR/$f" || same=0
done
if [ "$same" = 1 ] && [ -x "$DIR/v2node-core-rs" ] && [ ! -e "$DIR/v2node-core" ] && [ ! -L "$DIR/v2node-core" ]; then
    green "máy này đã chạy đúng bản $TAG, không cần làm gì"
    exit 0
fi

STAMP=$(date +%Y%m%d-%H%M%S)
B="$BACKUP_ROOT/$STAMP"
mkdir -p -m 700 "$BACKUP_ROOT" || die "không tạo được thư mục sao lưu"
SAVE=$(mktemp -d "$BACKUP_ROOT/.backup.XXXXXX") || die "không tạo được bản sao lưu"
for f in "${FILES[@]}"; do
    if [ -e "$DIR/$f" ] || [ -L "$DIR/$f" ]; then
        cp -a -- "$DIR/$f" "$SAVE/$f" || die "không sao lưu được $f"
    fi
done
touch "$SAVE/.with-geo" && cp -a "$CONF" "$SAVE/config.json" &&
    systemctl cat v2node > "$SAVE/v2node.service" 2>/dev/null &&
    "$DIR/v2node" version > "$SAVE/VERSION" 2>/dev/null &&
    mv -T "$SAVE" "$B" || die "sao lưu thất bại"
info "đã sao lưu bản cũ vào $B ($(head -1 "$B/VERSION"))"

info "cài bản Rust"
SINCE=$(date '+%Y-%m-%d %H:%M:%S')
if ! { install -m 644 "$TMP/geoip.dat" "$TMP/geosite.dat" "$DIR/" &&
       install -m 755 "$TMP/v2node-core-rs" "$TMP/v2node" "$DIR/" &&
       systemctl restart v2node; }; then
    red "không cài hoặc khởi động được bản mới"
    rollback "$B"
    exit 1
fi
# A manual restart resets NRestarts, so watch the main PID instead: a crash and
# automatic restart (or a stop) changes it.
PID0=$(systemctl show -p MainPID --value v2node)

info "kiểm tra trong ${WAIT}s"
ok=1; why=""
[ "${PID0:-0}" != 0 ] || { ok=0; why="dịch vụ không chạy"; }
for _ in $(seq "$WAIT"); do
    [ $ok = 1 ] || break
    sleep 1
    if ! systemctl is-active -q v2node; then ok=0; why="dịch vụ không chạy"; break; fi
    if [ "$(systemctl show -p MainPID --value v2node)" != "$PID0" ]; then ok=0; why="dịch vụ bị khởi động lại"; break; fi
done
if [ $ok = 1 ]; then
    if ! pgrep -P "$PID0" -x v2node-core-rs >/dev/null; then ok=0; why="v2node-core-rs không chạy"; fi
fi
if [ $ok = 1 ]; then
    if journalctl -u v2node --since "$SINCE" --no-pager -o cat 2>/dev/null | grep -q -E 'Load config file failed|^panic:|Get node info failed|Start core failed|Run nodes failed|Start node controller failed'; then
        ok=0; why="log có lỗi khi khởi động"
    fi
fi

if [ $ok = 1 ]; then
    rm -f -- "$DIR/v2node-core" || { rollback "$B"; exit 1; }
    green "XONG: $("$DIR/v2node" version | head -1) đang chạy"
    echo "Quay lại bản cũ: bash <(curl -Ls https://raw.githubusercontent.com/$REPO/main/script/install-rust.sh) rollback"
    exit 0
fi

red "bản Rust không ổn ($why). Log:"
journalctl -u v2node --since "$SINCE" --no-pager -o cat 2>/dev/null | sed -E 's/token=[^& "]+/token=***/g' | tail -20
rollback "$B"
exit 1
