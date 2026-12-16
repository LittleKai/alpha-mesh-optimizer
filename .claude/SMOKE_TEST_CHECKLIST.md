# Smoke Test Checklist — ALPHA Mesh Optimizer

Chạy trên **artifact đã build** (`alpha-mesh-optimizer.exe`, `mesh-opt-cli.exe`, gói ZIP portable) ở môi trường Windows thật trước khi phát hành.

## Trước khi test
- [ ] Build bản release sạch bằng `.agents/skills/build-and-release/scripts/build.ps1` (exit code `0`)
- [ ] Giải nén `build/release/alpha-mesh-optimizer-windows-v*.zip` ra một thư mục độc lập sạch, chạy `alpha-mesh-optimizer.exe` không qua Vite dev server

## Luồng chính
- [ ] **1. Kết quả là của LẦN CHẠY NÀY** — xác nhận version, timestamp trên title/topbar và thời lượng chạy khớp bản vừa build, không đọc từ file output cũ
- [ ] **2. CLI độc lập từ shell sạch** — chạy `mesh-opt-cli.exe --help` (exit `0`) và `mesh-opt-cli.exe analyze <model.glb|.fbx>` cho JSON thống kê polygon/m² hợp lệ
- [ ] **3. Chạy lần hai không sinh rác** — chạy lại `optimize` với cùng đầu ra hợp lệ (sau khi cho phép ghi mới) cho cùng cấu hình không làm nhân đôi mesh hay phình dung lượng bất thường
- [ ] **4. Analyze model > 80 MB & khóa bảo vệ LED** — mở file `.fbx` / `.glb` nặng, xác nhận danh sách hotspot, auto-lock LED/Planar/Anim hoạt động và nút tìm/khóa/mở khóa phản hồi đúng
- [ ] **5. Tối ưu & tương thích LumiStage WebGL2** — xuất `.glb` từ preset `50%` + `WebP <= 2048px`, kiểm tra file dưới `256 MiB`, mở thử vào LumiStage (`Import GLB`) dựng đủ mesh và đúng UV màn LED
- [ ] **6. Hủy tác vụ & hoàn tác sạch** — bấm `Hủy` giữa quá trình tối ưu: worker giải phóng lock, UI trở về trạng thái chọn file, không để lại file `.glb` dở dang đè lên input gốc
- [ ] **7. Tự cập nhật & đa nền tảng** — Windows (ZIP release): bấm `Cập nhật v<mới>` đóng app, thay file và mở lại đúng version mới. macOS Universal (`.dmg`): `lipo <binary> -verify_arch arm64 x86_64`, `mesh-opt-cli --help` & `arch -x86_64` chạy được, bấm `Tải bản v<mới>` mở `giaiphapsangtao.com/studio/mesh-optimizer` mà không thoát app, kéo vào Applications + `xattr -cr "/Applications/ALPHA Mesh Optimizer.app"` mở sạch.
- [ ] **8. Nén Video rời & nhúng `.ledstudio`** — kéo thả `.mp4`/`.mov` 4K chạy `Tối ưu & Xuất Video...` (xác nhận đầu ra `<=1080p`, `yuv420p`, `+faststart`, comment `alphaVideoOptimizer/1`), và tối ưu `.ledstudio` có video nhúng bật `--optimize-videos` (xác nhận `media[].id` giữ nguyên và `screens[].crop` scale đúng tỷ lệ trên LumiStage).
- [ ] **9. Local Web Bridge & Protocol `alpha-mesh-opt://serve`** — chạy `mesh-opt-cli.exe serve` hoặc bật nút `Web Bridge` trên GUI (`127.0.0.1:47821`), thả `.fbx`/`.glb` nặng vào LumiStage Web xác nhận tự tối ưu 2 pha + nạp sân khấu + xóa temp, và thử bấm đánh thức `alpha-mesh-opt://serve` khi app đang đóng và khi app đang mở nhưng Bridge đang tắt (không mở trùng cửa sổ); tắt `Web Bridge` khi job Web đang chạy ⇒ job bị hủy, temp bị xóa, request trên kết nối cũ nhận `503 BRIDGE_STOPPED`.
- [ ] **10. Single-instance (1 ứng dụng duy nhất)** — khi app đang chạy bình thường, thu nhỏ (minimized) hoặc ẩn trong System Tray, bấm mở lại `alpha-mesh-optimizer.exe` / shortcut (kể cả nhấp đúp nhanh 2 lần liên tiếp): không mở thêm process/cửa sổ thứ 2, cửa sổ đang chạy tự hiện lên và focus (mở file kèm tham số sẽ nạp ngay vào cửa sổ hiện có).

## Sau khi test
- [ ] Không có panic Rust hoặc lỗi uncaught JS trên GUI / CLI stderr
- [ ] Nếu phát hành lên B2 CDN, kiểm tra `version.json` và link `.zip` / `.dmg` / `.tar.gz` trả `HTTP/2 200` khớp `size`
- [ ] Vấn đề còn tồn đọng cập nhật vào `.claude/PROJECT_SUMMARY.md` (§7); bẫy im lặng mới ghi ở dạng nguyên tắc vào `.claude/IMPORTANT_FIXED_BUGS.md`
