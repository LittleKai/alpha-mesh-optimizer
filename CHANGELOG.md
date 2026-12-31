# Changelog — ALPHA Mesh Optimizer

Ghi nhận các thay đổi hướng người dùng theo từng phiên bản (song ngữ **VI / EN**).
Nguồn sự thật dùng chung cho `/pre-commit-review`, GitHub Release, Backblaze B2 `version.json` và hộp thoại cập nhật trong ứng dụng.

## [1.8.3] - 2026-12-31

### 🇻🇳 Tiếng Việt
- **Tính năng mới & Cải tiến:**
  - Hộp thoại "Có gì mới" tự động hiển thị thay đổi phiên bản bằng tiếng Việt/Anh ngay sau khi cập nhật ứng dụng, kèm trình hiển thị ghi chú phát hành có cấu trúc.
- **Sửa lỗi & Tinh chỉnh:**
  - Bảo toàn trọn vẹn hệ xương (`skins`), hoạt ảnh (`animations`), morph targets và metadata khi tối ưu mô hình `.glb` có rig thay vì làm mất dữ liệu hoạt ảnh.
  - Dọn sạch extension WebP không còn dùng khi xuất chế độ tương thích phổ quát và giữ nguyên UTF-8 tiếng Việt khi đóng gói ghi chú phát hành.

### 🇬🇧 English
- **Features & Improvements:**
  - Automatic "What's New" dialog after app updates with structured, language-aware VI/EN release notes.
- **Bug Fixes & Refinements:**
  - Preserved skeletal rigs (`skins`), `animations`, morph targets, and metadata intact when optimizing rigged `.glb` models instead of stripping animation tracks.
  - Cleaned up unused WebP extension requirements in Universal compatibility mode and preserved UTF-8 bilingual release notes in release packaging.

## [1.8.2] - 2026-12-31

### 🇻🇳 Tiếng Việt
- **Tính năng mới & Cải tiến:**
  - Động cơ tối ưu hình khối WorldError mới giữ sắc nét viền, bậc bệ và pháp tuyến dải hẹp, tự nâng chi tiết khi còn dư ngân sách tam giác Web.
  - Tự động phát hiện và gộp bản sao vật thể lặp (`EXT_mesh_gpu_instancing`) tốc độ cao, đồng bộ cấu hình chuẩn Web v4 giữa App, Bridge và CLI.
  - Hộp thoại cập nhật mới hiển thị tiến trình tải theo thời gian thực, kiểm tra toàn vẹn SHA-256 và hỗ trợ hủy tải an toàn.
- **Sửa lỗi & Tinh chỉnh:**
  - Tránh nhận nhầm tỷ lệ đơn vị cm/mm khi mô hình có mặt sàn chụp hoặc nền trời trải rộng.
  - Bảo toàn bản sao GPU instancing và tăng tương thích vật liệu/ánh sáng khi mở lại file `.glb`.

### 🇬🇧 English
- **Features & Improvements:**
  - New WorldError shape-first optimization engine preserves crisp rims, pedestal edges, and strip normals while upgrading detail within remaining Web triangle headroom.
  - Fast automatic instancing deduplication (`EXT_mesh_gpu_instancing`) and unified Web profile v4 across Desktop App, Local Bridge, and CLI.
  - Streaming update progress modal with real-time download progress, SHA-256 integrity verification, and safe cancellation.
- **Bug Fixes & Refinements:**
  - Prevented oversized studio floors or sky domes from triggering false cm/mm unit rescaling.
  - Preserved GPU instancing and improved material/lighting compatibility when re-opening `.glb` files.
