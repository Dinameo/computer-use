# computer-use

## Tổng quan

Repository `computer-use` hiện đang ở trạng thái **khởi tạo khung dự án ban đầu (initial repository scaffold)**. Thư mục dự án chưa chứa mã nguồn ứng dụng; các tệp cấu hình Git cơ bản (`.gitignore` và `README.md`) đã được chuẩn bị sẵn trước khi bổ sung mã nguồn và đẩy lên GitHub.

## Cấu trúc thư mục hiện tại

```text
computer-use/
├── .gitignore   # Quy tắc loại trừ file nhạy cảm, dependency, build, cache, log và file nặng
└── README.md    # Tài liệu giới thiệu và hướng dẫn dự án
```

## Yêu cầu môi trường & Hướng dẫn cài đặt / chạy

- Hiện chưa có mã nguồn hoặc tệp khai báo phụ thuộc (như `package.json`, `pyproject.toml`, `requirements.txt`, v.v.) trong repository.
- Yêu cầu môi trường, bước cài đặt dependency, cấu hình biến môi trường (nếu có) và lệnh chạy/kiểm thử sẽ được cập nhật bám sát mã nguồn thực tế ngay khi mã nguồn được thêm vào dự án.

## Lưu ý bảo mật & quản lý tệp

- Không commit tệp chứa thông tin nhạy cảm (`.env`, API key, token, private key, credentials). Nếu dự án cần biến môi trường, chỉ commit mẫu `.env.example` không chứa giá trị thật.
- Không commit thư mục dependency/cache/build (`node_modules/`, `.venv/`, `__pycache__/`, `dist/`, `build/`) hoặc các tệp nặng vượt giới hạn GitHub (>100MB).
