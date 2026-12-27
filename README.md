<img src="assets/icon.png" width="96" alt="">

# adiff

수 GB 파일도 바로 열리는 미니멀한 좌우 비교·병합 도구. Rust + [GPUI](https://gpui.rs), Windows / macOS / Linux.

```sh
cargo run --release -- LEFT RIGHT
```

인자 없이 실행한 뒤 파일을 창에 끌어다 놓거나, 상단의 경로를 클릭해 열 수도 있습니다.

| 옵션 | |
|---|---|
| `--wrap` | 긴 줄 자동 줄바꿈 |
| `-d`, `--diffs-only` | 다른 부분만 표시 |
| `-e`, `--ignore-eol` | 줄 끝(CRLF/LF) 차이만 무시 |
| `-w`, `--ignore-whitespace` | 공백·탭·줄 끝(CRLF/LF) 차이 무시 |
| `--timing` | 기동·프레임 시간을 stderr로 출력 |

## 단축키

macOS에서는 Ctrl 대신 Cmd, Alt 대신 Option입니다.

| 키 | 동작 |
|---|---|
| Alt+↓ / Alt+↑ (F8 / Shift+F8) | 다음 / 이전 차이 |
| Alt+→ / Alt+← | 현재 차이를 오른쪽 / 왼쪽에 반영 (가운데 화살표 클릭과 같음) |
| Alt+Z | 자동 줄바꿈 |
| Alt+D | 다른 부분만 표시 (같은 줄은 `N equal lines` 한 줄로 접힘) |
| Alt+E | 줄 끝(CRLF/LF)만 무시 |
| Alt+W | 공백·줄 끝 무시 |
| Ctrl+S / Ctrl+Shift+S | 현재 쪽 / 양쪽 저장 |
| Ctrl+Z / Ctrl+Y | 실행 취소 / 다시 실행 (양쪽 공통) |
| Ctrl+O | 파일 열기 (두 개를 고르면 양쪽에) |
| F5 | 디스크에서 바뀐 파일은 다시 읽고, 아니면 처음부터 다시 비교 |
| F6 | 반대쪽으로 커서 이동 |

## 대용량 처리 방식

- **즉시 표시** — 앞 256KB를 먼저 비교해 보여 주고, 전체 비교는 백그라운드에서 합니다.
- **메모리 매핑** — 8MB가 넘는 파일은 매핑만 하므로 필요한 부분만 OS가 읽고 회수합니다.
- **내용 기반 블록** (`load.rs`) — 줄 해시가 특정 값일 때 블록을 끊습니다. 앞쪽에 줄이 삽입돼도 뒤쪽 블록은 양쪽이 똑같이 나뉩니다. 모든 코어로 병렬 처리합니다.
- **2단계 diff** (`diff.rs`) — 블록 해시로 같은 구간을 건너뛰고, 다른 구간만 줄 단위로 비교합니다. 긴 구간은 양쪽에 한 번씩만 나오는 줄로 잘라 histogram diff를 적용하고, 반복이 심한 구간은 단계 수를 제한한 Myers를 씁니다.
- **비슷한 줄 짝짓기** (`pair.rs`) — 달라진 구간 안에서 서로 고쳐 쓴 줄을 찾아 같은 행에 놓고, 달라진 단어를 강조합니다.
- **블록 단위 편집** (`doc.rs`) — 수정한 블록(약 64KB)만 메모리에 복사하고, 줄 번호는 Fenwick tree로 찾습니다. 줄마다 오프셋을 저장하지 않습니다. 편집 후에는 주변만 다시 비교합니다.
- **긴 줄 분할** (`text.rs`) — 8~16KB를 넘는 줄은 내용 기준으로 나눠 표시합니다(줄 번호 자리에 `·`). 한 줄짜리 수백 MB JSON도 일반 파일처럼 다룹니다.
- **보이는 행만 그리기** (`layout.rs`, `ui/paint.rs`) — 줄바꿈·커서·선택은 고정폭 격자 계산이라 글꼴 측정이 필요 없습니다.

측정: `cargo run --release --example bench -- LEFT RIGHT` (`--generate DIR MB`로 예제 생성)

## 알아둘 점

- 인코딩은 UTF-8, CP949, UTF-16, Windows-1252를 자동 인식하며 BOM 유무까지 저장 시 유지합니다. 인코딩이 서로 달라도 글자를 기준으로 비교하고, 차이를 반영할 때는 받는 파일의 인코딩으로 바꿉니다. 표현할 수 없는 문자는 거부합니다.
- 인식이 틀렸으면 상태바의 인코딩 이름을 눌러 직접 고릅니다. 영문이 거의 없고 BOM도 없는 UTF-16은 자동으로 알 수 없습니다.
- 인코딩이 다른 두 파일에서 8KB가 넘는 비ASCII 줄은 나뉘는 위치가 달라, 같은 내용도 다르게 표시될 수 있습니다.
- 줄 끝을 무시하고 비교하는 동안에는, 반영하는 줄의 줄 끝을 받는 파일(첫 줄 기준)에 맞춥니다. 무시하지 않을 때는 줄 끝도 내용으로 보고 그대로 복사합니다.
- 다른 부분만 볼 때 접힌 줄을 걸쳐 선택하면 복사·삭제에 접힌 줄도 포함됩니다.
- UTF-16 파일은 전체를 메모리에서 변환하므로 수 GB 파일에는 적합하지 않습니다.
- 저장은 같은 폴더에 임시 파일을 쓴 뒤 교체합니다. 파일 크기만큼의 여유 공간이 필요합니다.
- macOS·Linux에서 열어 둔 대용량 파일을 다른 프로그램이 잘라내면(truncate) 앱이 종료될 수 있습니다(mmap의 한계).

## 빌드 준비물

- Windows: Visual Studio Build Tools (C++), Windows SDK
- macOS: Xcode (Metal 컴파일러 포함)
- Debian/Ubuntu: `sudo apt install build-essential pkg-config libfontconfig-dev libwayland-dev libxkbcommon-dev libxcb1-dev libxkbcommon-x11-dev libvulkan1`

테스트: `cargo test` — 화면 조작 테스트도 디스플레이 없이 실행됩니다.

## 라이선스

[MIT](LICENSE)
