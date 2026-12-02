# Kết quả benchmark giao diện PowerPoint

Ngày thực hiện: 2026-12-02 (UTC). Hai slide dùng dummy text, cùng palette navy, teal, amber và nền sáng.

## Tóm tắt

- Hai agent tạo hai bản PPTX riêng: slide tiêu đề và slide nội dung.
- Mỗi bản được kiểm tra bằng một click nền và một thao tác kéo chuột; ảnh trước/sau xác nhận kết quả.
- Tester A lưu thanh teal ở hình học ban đầu sau khi xác minh thao tác kéo. Tester2 lưu thanh teal sau khi kéo sang phải.
- Không sửa tài liệu Word. Khung Document Recovery trong PowerPoint được giữ nguyên.
- Runtime không cung cấp bộ đếm token cho hai lượt agent; không thể báo số token đáng tin cậy.

## Benchmark chạy song song #57

Hai tester nhận cùng một tác vụ trên hai bản trình chiếu độc lập. Do dùng chung màn hình và con trỏ, các thao tác chuột được tuần tự hóa.

| Agent | Độ trễ phản hồi đầu tiên | Bắt đầu UI | Hoàn tất đã xác minh | Thời gian UI | Từ dispatch đến xong | Kết quả |
| --- | ---: | --- | --- | ---: | ---: | --- |
| Tester A | 9 giây | 09:33:58 | 09:34:59 | 1:01 | 4:41 | Click nền; vòng tròn teal kéo phải đúng 20 px |
| Tester2 B | 18 giây | 09:37:55 (tiếp tục sau xác minh cửa sổ) | 09:39:59 | 2:04 | 9:33 | Click nền; vòng tròn teal kéo phải đúng 20 px |

Thời gian end-to-end gồm thời gian chờ slot và xác minh cửa sổ. Bản chạy đầu của A bị dừng trước thao tác kéo vì sửa lại mô tả đích; các số liệu trong bảng là lượt chạy trên bản đã chỉnh sửa.

## Tạo slide và kiểm tra UI #54

### Tester A — slide tiêu đề

- Nhận phản hồi đầu tiên lúc 10:36:38; thời điểm dispatch không có trong payload nên không tính được độ trễ phản hồi.
- Bắt đầu UI lúc 10:36:56; hoàn tất và nhả focus lúc 10:48:04. Khoảng thời gian từ bắt đầu đến hoàn tất là 11:08, bao gồm chỉnh slide và xác minh.
- Click nền tại `(900, 590)` được xác minh. Thao tác kéo thanh teal được chụp ảnh trước/sau; sau đó khôi phục chính xác hình học ban đầu và lưu file.

### Tester2 B — slide nội dung

- Dispatch và phản hồi đầu tiên đều lúc 10:36:20 UTC: độ trễ phản hồi 0 giây.
- Các slot UI ban đầu bị gián đoạn do xác minh focus/cửa sổ; timestamp bắt đầu của lượt thao tác cuối không được ghi lại. File được lưu lúc 11:09:19 UTC; vì thiếu timestamp bắt đầu, không báo thời gian hoàn thành end-to-end.
- Click nền trắng tại `(923, 602)` không đổi nội dung slide. Kéo thanh teal từ `(616, 625)` đến `(636, 625)`; ảnh sau xác nhận thanh dịch sang phải, không bị co giãn. File đã lưu.

### Token

Không có số token đầu vào/đầu ra/tổng cho các agent trong dữ liệu Orca của hai lượt. Cần ghi nhận usage counter từ provider ở các benchmark sau; không suy ra từ thời lượng.

## Tệp

- [Slide tiêu đề (PPTX)](title-slide.pptx) · [Preview](title-slide.png)
- [Slide nội dung (PPTX)](content-slide.pptx) · [Preview](content-slide.png)

## Issue liên quan

Issue #3 (`bug(cli): expose act timing and payload metrics in cu responses`) vẫn mở: benchmark này không thay đổi CLI và không cung cấp payload/token metrics cần thiết để xem issue đó đã được khắc phục. Issues #1 và #2 không thuộc phạm vi này.
