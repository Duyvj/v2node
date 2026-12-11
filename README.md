# v2node (Rust)

Bản viết lại bằng Rust của [wyx2685/v2node](https://github.com/wyx2685/v2node), node backend cho panel V2board (bản sửa của wyx2685).
A Rust port of wyx2685/v2node, the V2board node backend. Same config file, same command line, same panel API.

## Cấu trúc

| Thành phần | Ngôn ngữ | Việc |
|---|---|---|
| `v2node` (`rust/app`) | Rust | dòng lệnh, đọc config (JSON/YAML/TOML/env), log, nói chuyện với panel, đồng bộ user, báo traffic và thiết bị online, tự nạp lại config, giám sát `v2node-core` |
| `v2node-core` (`rust/core`) | Go | lõi xray đã sửa, giới hạn tốc độ/thiết bị, dựng inbound, xin/gia hạn chứng chỉ SSL (lego), dùng nguyên code gốc |

Hai chương trình nói chuyện qua Unix socket nội bộ. Vẫn chỉ một dịch vụ systemd `v2node`; `v2node` tự bật `v2node-core`, và nếu lõi chết thì thoát theo để systemd khởi động lại, giống bản gốc.

Mọi chức năng, khóa config, lệnh và request gửi panel giống bản gốc; bằng chứng nằm trong `rust/` (`DECISIONS.md`, `HANDOFF.md`, bộ mẫu ghi từ bản Go trong `rust/tools/cases-linux-go/`).

## Thay v2node đang chạy bằng bản Rust (1 lệnh)

Chạy bằng root trên VPS đã cài v2node (Linux x86_64 hoặc arm64):

```bash
bash <(curl -Ls https://raw.githubusercontent.com/Duyvj/v2node/main/script/install-rust.sh)
```

Script sẽ:
1. Tải gói `v2node-linux-<kiến trúc>.zip` của Release mới nhất (`v1.0.1`) (x86_64 hoặc arm64), kiểm tra checksum.
2. Sao lưu bản đang chạy vào `/root/v2node-backups/<thời gian>/`.
3. Cài bản Rust vào thư mục cũ (`/usr/local/v2node/`), khởi động lại dịch vụ. Config `/etc/v2node/config.json` và file dịch vụ giữ nguyên.
4. Theo dõi 30 giây. Dịch vụ chết, bị khởi động lại, hoặc log báo lỗi khởi động thì **tự quay lại bản cũ**.

Không cài nếu v2node cũ đang không chạy (sửa bản cũ trước). Máy đã chạy đúng bản này thì không làm gì.

Node đã cài bằng script cũ của repo này cũng cập nhật được như trước: `v2node update` (tải bản Latest, gói `v2node-linux-64.zip` / `v2node-linux-arm64-v8a.zip` gồm cả `v2node` và `v2node-core`).

Quay lại bản cũ bất cứ lúc nào:

```bash
bash <(curl -Ls https://raw.githubusercontent.com/Duyvj/v2node/main/script/install-rust.sh) rollback
```

## Tùy chọn thêm (không có ở bản gốc)

`DisableSniffing` (từ v1.0.1): tắt sniffing (http/tls/quic) của inbound cho từng node. Mặc định `false`, giống bản gốc.

```json
"Nodes": [
  { "ApiHost": "https://panel.example.com", "NodeID": 1, "ApiKey": "...", "Timeout": 15, "DisableSniffing": true }
]
```

Khi tắt, xray không đọc tên miền từ gói tin đầu nữa: tiết kiệm CPU một chút, nhưng các luật chặn/định tuyến theo tên miền trên panel chỉ áp dụng khi client gửi tên miền (không áp dụng cho kết nối client đã tự phân giải ra IP).

## Build

```bash
# v2node-core (Go >= 1.25)
CGO_ENABLED=0 GOEXPERIMENT=jsonv2 go build -trimpath -ldflags "-s -w" -o v2node-core ./rust/core
# v2node (Rust, static)
cd rust/app && cargo build --release --target x86_64-unknown-linux-musl
```

Đặt `v2node-core` cạnh `v2node` (hoặc chỉ đường bằng biến `V2NODE_CORE`).

## Giấy phép

MPL-2.0, như bản gốc (`LICENSE`). README gốc: `README.upstream.md`.
