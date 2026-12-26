# Open Gaps — ALPHA Mesh Optimizer

Chỉ chứa lỗ hổng có bằng chứng nhưng chưa vá trong phiên. Đóng bằng code + test rồi chuyển xuống `.claude/archive/OPEN_GAPS_ARCHIVE.md`.

## GAP-001 — Chưa có công cụ so ảnh trước/sau trong repo

- **Trạng thái:** open
- **Harness & Session ID:** claude · 34d2447d-310e-4aaa-bdd6-f5372f6a1c78
- **Sessions:** 2026-12-26
- **Bằng chứng:** Ba lần trong cùng đợt làm `WorldError`, bộ đo báo `ok` hoặc tốt hơn mà ảnh xấu đi rõ: ngưỡng `30 mm` làm bết râu và lông; viền bệ gãy với `p95 = 0.0007 mm` nhưng `max = 59.1 mm`; siết viền `1×` làm rồng thô (`whiteDiff` `27.5` lên `31.3`). Cả ba chỉ lộ ra nhờ dựng ảnh bằng script tạm ngoài repo.
- **Nguyên nhân:** `quality.rs` đo từng mesh theo mm, không đo phần nhìn thấy của cả cảnh; `scripts/` chỉ có `verify-led-studio-roundtrip.mjs`.
- **Lý do chưa vá ngay:** Cần chọn mô hình mẫu được phép đưa vào repo (file đang dùng để thử là của khách, không được commit) và chốt cách chọn góc nhìn; vượt phạm vi đợt sửa này.
- **Điều kiện đóng:** Một script trong `scripts/` nhận hai file GLB (đọc được Meshopt và `EXT_mesh_gpu_instancing`) cùng hộp vùng nhìn, dựng ảnh trực giao cùng góc, in độ lệch điểm ảnh và IoU bóng vật; có mô hình mẫu tự sinh và test chứng minh nó báo khi viền tròn bị gãy.
- **Tạm thời:** Làm theo mục 11 của `.claude/SMOKE_TEST_CHECKLIST.md`.
