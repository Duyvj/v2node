# v2node v1.2.1

v2node là chương trình chạy trên máy chủ node, kết nối với panel V2board của wyx2685. Bản này dùng Rust cho cả hai tiến trình trong cùng một dịch vụ.

- `v2node` đọc cấu hình, trao đổi với panel, đồng bộ người dùng, báo lưu lượng và giám sát tiến trình con.
- `v2node-core-rs` xử lý kết nối, định tuyến, giới hạn tốc độ và thiết bị, cấp và gia hạn chứng chỉ ACME. Đây là core duy nhất. Bạn có thể giữ khóa `Core` trong cấu hình cũ, chương trình sẽ bỏ qua giá trị của khóa này.

Không cần cài Go hoặc chạy thêm một dịch vụ cho core. Hai tiến trình trao đổi qua Unix socket. Nếu core thoát, `v2node` cũng thoát để trình quản lý dịch vụ khởi động lại.

## Cài mới

Dùng tài khoản root trên Linux x86_64 hoặc arm64. Chạy lệnh sau, chọn `y` khi được hỏi có tạo cấu hình hay không, rồi nhập địa chỉ panel, ID node và khóa kết nối.

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/Duyvj/v2node/main/script/install.sh) v1.2.1
v2node status
v2node log
```

Cấu hình nằm ở `/etc/v2node/config.json`. Nếu bỏ qua bước tạo cấu hình, chạy `v2node generate` sau khi cài.

## Nâng cấp và quay lại bản cũ

Nếu dịch vụ đang chạy bằng systemd, dùng lệnh sau để nâng cấp có sao lưu.

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/Duyvj/v2node/main/script/install-rust.sh)
```

Script mặc định tải v1.2.1 theo kiến trúc máy và kiểm tra SHA-256 trong tệp `.dgst`. Nếu dịch vụ cũ đang dừng, hãy sửa và khởi động lại dịch vụ trước. Script lưu bản cũ trong `~root/v2node-backups/`, giữ nguyên cấu hình và tệp dịch vụ, rồi cài hai chương trình cùng `geoip.dat` và `geosite.dat`.

Trong 30 giây đầu, nếu dịch vụ dừng, đổi PID, không có core chạy hoặc nhật ký báo lỗi khởi động, script tự khôi phục bản cũ. Khi nâng cấp thành công, script xóa `v2node-core` cũ khỏi thư mục chạy. Bản sao lưu vẫn giữ tệp này nếu trước đó có.

Để khôi phục bản sao lưu gần nhất, chạy lệnh sau. Có thể thêm đường dẫn thư mục sao lưu sau `rollback` để chọn bản khác. Lệnh khôi phục các chương trình và dữ liệu địa lý, giữ nguyên cấu hình và tệp dịch vụ hiện tại.

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/Duyvj/v2node/main/script/install-rust.sh) rollback
```

Nếu đã cài trình quản lý của repo, `v2node update` tải bản mới nhất và `v2node update 1.2.1` chọn đúng phiên bản. Hai lệnh này dùng `install.sh`, không tạo bản sao lưu để quay lại như `install-rust.sh`.

## Lưu ý khi vận hành

- `DisableSniffing` đặt riêng trong từng phần tử của `Nodes`. Mặc định là `false`. Khi đặt `true`, core không dò tên miền từ dữ liệu đầu kết nối. Nếu client chỉ gửi IP, các luật theo tên miền có thể không khớp.
- Khi panel thay đổi cấu hình, node có thể phải khởi động lại. Phần lưu lượng chưa gửi lên panel có thể mất như ở bản cũ. Thay đổi luật định tuyến dùng chung có thể làm các node khác nạp lại.
- Khi sửa cấu hình, hãy ghi đủ nội dung vào tệp tạm cùng thư mục, kiểm tra quyền truy cập rồi đổi tên tệp đó thành `config.json` bằng `mv`. Cách thay tệp nguyên tử này tránh để dịch vụ đọc trúng tệp đang ghi dở.
- ACME hỗ trợ HTTP-01 và DNS-01. Các nhà cung cấp DNS được hỗ trợ gồm `cloudflare`, `alidns`, `dnspod`, `tencentcloud`, `httpreq` và `exec`. Xem [phạm vi hỗ trợ và khác biệt so với bản Go](core-rs/V2NODE.md).

## Biên dịch trên Linux

Cài Rust qua rustup (đã kiểm tra với Rust 1.100.0), Git, trình biên dịch C/C++, make, CMake, Perl, pkg-config và musl-tools. Chạy từ thư mục gốc của repo. Bản x86_64 dùng các lệnh sau.

```bash
set -e
export V2NODE_VERSION=v1.2.1
target=x86_64-unknown-linux-musl
rustup target add "$target"
(cd rust/app && cargo test --locked && cargo build --locked --release --target "$target")
(cd core-rs && cargo build --locked --release --target "$target" --bin v2node-core-rs)
mkdir -p dist
cp "rust/app/target/$target/release/v2node" "core-rs/target/$target/release/v2node-core-rs" dist/
strip dist/v2node dist/v2node-core-rs
dist/v2node version
dist/v2node-core-rs --version
```

Để biên dịch chéo cho arm64 từ x86_64, cài thêm `gcc-aarch64-linux-gnu` và `binutils-aarch64-linux-gnu`. Các thư viện C của core cần tắt fortify và dùng [tệp tương thích](script/armshim.c) khi dùng GCC với header glibc để liên kết musl.

```bash
set -e
export V2NODE_VERSION=v1.2.1
target=aarch64-unknown-linux-musl
rustup target add "$target"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-gnu-gcc
(cd rust/app && cargo build --locked --release --target "$target")
mkdir -p dist-arm64
aarch64-linux-gnu-gcc -O2 -fno-stack-protector -c script/armshim.c -o dist-arm64/isoc23.o
(
  export CC_aarch64_unknown_linux_musl=aarch64-linux-gnu-gcc
  export AR_aarch64_unknown_linux_musl=aarch64-linux-gnu-ar
  export CFLAGS_aarch64_unknown_linux_musl="-U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=0 -fno-stack-protector"
  export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C link-arg=$PWD/dist-arm64/isoc23.o -C link-arg=-lc -C link-arg=-lgcc"
  cd core-rs
  cargo build --locked --release --target "$target" --bin v2node-core-rs
)
cp "rust/app/target/$target/release/v2node" "core-rs/target/$target/release/v2node-core-rs" dist-arm64/
aarch64-linux-gnu-strip dist-arm64/v2node dist-arm64/v2node-core-rs
```

Đặt hai chương trình cùng thư mục, hoặc đặt `V2NODE_CORE_RS` thành đường dẫn tuyệt đối tới core. Chép `geoip.dat` và `geosite.dat` từ gói phát hành vào cạnh core để dùng luật địa lý. Gói `v2node-linux-64.zip` hoặc `v2node-linux-arm64-v8a.zip` chứa bốn tệp này cùng `LICENSE` và `README.md` ngay ở cấp đầu tiên. Tệp `.zip.dgst` đi kèm có dòng `SHA2-256=` theo sau là mã SHA-256 của ZIP.

## Tác giả và giấy phép

Phần điều khiển được viết lại từ [wyx2685/v2node](https://github.com/wyx2685/v2node), theo [MPL-2.0](LICENSE). Xem thêm [README gốc](README.upstream.md).

Core dựa trên [cfal/shoes](https://github.com/cfal/shoes) của Alex Lau, theo [giấy phép MIT](core-rs/LICENSE). Mã nguồn trong `core-rs/` được lấy từ bản fork ở commit `294e356`. Xem [ghi công bên thứ ba](core-rs/THIRD_PARTY_NOTICES.md) và [giấy phép các thư viện](core-rs/licenses/). Một số công cụ kiểm thử đối chiếu dùng Go. Hai chương trình phát hành đều được biên dịch bằng Rust.
