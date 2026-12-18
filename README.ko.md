<div align="center">

<img src="ui/assets/icon.svg" width="84" alt="TailnetDesk" />

# TailnetDesk

같은 Tailscale 네트워크에 있는 Windows PC를 제어하고 여러 모니터를 원하는 위치에 배치하세요.

[![Download — shrimpdev.win](https://img.shields.io/badge/Download-shrimpdev.win-087f75)](https://shrimpdev.win/ko/programs/tailnet-desk/)
[![Checks](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml/badge.svg)](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml)
[![License — GPL-3.0-only](https://img.shields.io/badge/License-GPL--3.0--only-365a92)](LICENSE)
[![Version — 1.1.0](https://img.shields.io/badge/Version-1.1.0-365a92)](https://shrimpdev.win/ko/programs/tailnet-desk/)
![Stack — Tauri 2 · Rust](https://img.shields.io/badge/Stack-Tauri_2_%C2%B7_Rust-485260)
![Platform — Windows 10/11 x64](https://img.shields.io/badge/Platform-Windows_10%2F11_x64-485260)
![Languages — KO · EN · ZH · JA](https://img.shields.io/badge/Languages-KO_%C2%B7_EN_%C2%B7_ZH_%C2%B7_JA-485260)

**[공식 사이트 및 Windows 다운로드 (shrimpdev.win)](https://shrimpdev.win/ko/programs/tailnet-desk/)**

[English](README.md) | **한국어**

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/tailnet-desk-launcher-dark.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/tailnet-desk-launcher-light.png" />
  <img src="docs/screenshots/tailnet-desk-launcher-light.png" alt="같은 테일넷의 PC와 연결 상태를 표시하는 TailnetDesk 시작 화면" />
</picture>

</div>

## 1.1.0의 새 기능

- **원격 해상도 변경**에서 원하는 크기를 고르거나 **내 화면에 맞추기**를 누르세요. 15초 안에 유지를 누르면 연결을 끊을 때까지 적용되고, 연결이 끝나면 원래 해상도로 돌아갑니다.
- **호스트 화면 가리기**를 호스트 보안 설정에서 허용하면 원격 작업 중 호스트의 실제 모니터를 검게 가릴 수 있습니다. 호스트 앞에서 **Ctrl+Alt+Shift+Esc**를 누르면 바로 해제됩니다.
- **화면 공유 일시 정지**로 호스트에서 개인 작업을 할 수 있습니다. 호스트에서 **Ctrl+Alt+Shift+P**를 누르면 영상 전송, 원격 입력, 클립보드 공유, 파일 전송이 멈춥니다. 다시 누르면 공유를 재개합니다.
- 첫 화면의 **내 PC에 연결 중** 표시줄과 **상태** 열에서 접속 중인 PC를 확인하세요. PC를 우클릭해 숨기거나 **Ctrl+K**로 오프라인 PC를 한꺼번에 숨길 수 있습니다. 숨긴 PC는 목록 아래에서 다시 표시할 수 있습니다.

## 다운로드 및 설치

공식 사이트에서 원하는 언어를 선택해 Windows 10/11 x64 설치 파일을 받으세요.

[English](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어](https://shrimpdev.win/ko/programs/tailnet-desk/) · [简体中文](https://shrimpdev.win/zh/programs/tailnet-desk/) · [日本語](https://shrimpdev.win/ja/programs/tailnet-desk/)

1. 두 PC에 Tailscale과 TailnetDesk를 설치하고 같은 테일넷에 로그인합니다.
2. **호스트**(제어받을 PC)에서 **설정 → 호스트 보안 → 원격 허용**을 켭니다. 기본값은 꺼짐입니다. 필요하면 **방화벽 규칙**을 켜세요. 앱이 Windows 방화벽 COM API를 통해 Tailscale 주소 대역과 호스트 포트에 맞춰 규칙을 자동으로 설정합니다.
3. **뷰어**(지금 사용하는 PC)에서 호스트를 선택합니다. 처음 연결할 때 호스트에 표시된 SHA-256 지문과 비교한 뒤 신뢰를 승인하세요. 앱이 최초 지문을 저장하고(TOFU) 이후 지문이 바뀌면 연결을 중단합니다.
4. 호스트에서 연결 요청을 승인합니다. 자리를 비운 동안 접속하려면 호스트 소유자가 미리 무인 PIN을 설정할 수 있습니다. 앱이나 호스트의 시스템 트레이에서 연결을 끊을 수 있습니다. 새 연결도 막으려면 원격 허용을 끄세요.

## 원격 앱의 활성 창 옮기기

1. 뷰어에서 **F8**을 누르면 원격 PC의 활성 창을 찾습니다. 다른 모니터에 있어 화면에 보이지 않는 창도 찾을 수 있습니다.
2. 제목을 확인하고 옮길 모니터를 클릭하세요. 다른 화면의 창을 지금 보고 있는 화면으로 가져올 때는 **Enter**를 누르세요. 숫자 키나 방향키로도 목적지를 선택할 수 있습니다. **Esc**로 취소합니다.
3. 앱 창이 이동한 뒤에도 지금 보던 화면이 유지됩니다. 목적지를 보려면 **보기**, 같은 창을 원래 위치로 되돌리려면 **실행 취소**를 누르세요. 창을 직접 다시 옮기거나 모니터 구성이 바뀌면 복원할 수 없습니다.

상단 툴바와 모니터 메뉴에서도 **창 옮기기**를 열 수 있습니다. 다른 화면의 영상을 켤 필요가 없습니다. 제목 표시줄을 일반 드래그할 때는 Windows의 기본 동작이 유지됩니다. 다른 모니터의 활성 창을 찾으려면 두 PC를 모두 업데이트하세요. 보기 전용 세션, 보안 화면, 권한이 더 높은 앱과 화면 캡처가 제한된 창에서는 이동할 수 없습니다.

## 여러 모니터 배치하기

원하는 모니터만 골라 별도 창으로 분리하고 자석 스냅으로 창 가장자리를 맞출 수 있습니다. 한 창에 모아 보려면 큰 화면 옆에 두 화면을 쌓는 1/(1/1), 위 한 화면과 아래 세 열, 2×2 등 스플릿 템플릿을 선택하세요.

경계선을 끌어 칸의 크기를 조절하세요. **모니터 배지**를 경계선에 놓으면 두 화면 사이에 끼워 넣고, 다른 칸 중앙에 놓으면 자리를 바꿉니다. 파란 선과 미리보기에서 들어갈 위치를 확인할 수 있습니다. 배지를 두 번 클릭하면 주 영역과 바뀝니다. 우클릭이나 더보기 메뉴에서 분리했던 화면을 **다시 합치기**도 가능합니다.

배치 변경창에서 **완료** 또는 **Enter**를 누르면 배치를 유지한 채 편집창이 닫힙니다. **스플릿 종료**를 누르면 현재 창에는 활성 모니터만 남습니다. 칸 순서를 바꿔도 모니터 번호는 유지됩니다. **마지막**으로 연결할 때 이전과 모니터 구성이 다르면 기본 화면으로 열고 변경 사실을 알려줍니다.

![모니터 배지로 화면을 교환하고 경계선으로 영역 크기를 조절하는 스플릿 뷰어](docs/screenshots/tailnet-desk-viewer-split.png)

- **툴바를 열고 옮기세요.** 접힌 위치 가까이에서 화살표가 나타나면 그 위에 포인터를 올리거나 **Ctrl+Alt+Home**을 누르세요. PC 이름이나 빈 부분을 끌어 위치를 바꿀 수 있습니다. 분리한 성능 정보는 숫자를 잡고 화면 끝까지 옮기세요.
- **툴바 편집**의 항목 이름을 누르면 바로 실행됩니다. 눈 아이콘으로 표시 여부를 바꿉니다. 아래의 **단축키**에서 명령을 고르고 원하는 키나 조합을 누른 뒤 **저장**하세요. 이 클라이언트에서 연결하는 모든 PC에 적용됩니다. Windows가 먼저 처리하는 조합은 앱에 전달되지 않을 수 있습니다.
- **클릭으로만 열기**와 **배경 투명도**는 상단 툴바와 빠른 액션이 공유합니다. 클릭으로만 열기를 켜면 화살표를 눌러야 열립니다. 투명도는 성능 정보에도 적용됩니다.
- **빠른 액션을 다시 여세요.** 화면 옆 가장자리 가운데에 나타난 화살표 위에 포인터를 올리세요. 완전히 숨겼을 때는 위쪽 **빠른 액션** 버튼이나 **Ctrl+Alt+Q**를 사용하세요.
- **빠른 액션은 원격 PC별로 편집합니다.** **Ctrl+Alt+Space → 편집**에서 개인 액션의 이름, 순서, 아이콘, 실행 키를 바꿉니다. 공통 단축키와 겹치면 공통 명령이 우선합니다. **파일 선택**으로 가져올 수 있는 아이콘은 정지 이미지 PNG·JPEG·WebP·ICO이며 최대 5 MiB, 가로·세로 각각 4096px까지입니다. 뷰어에 64×64 PNG 사본만 저장합니다.
- **모니터가 없는 PC**에서는 호스트에 MttVDD 드라이버를 별도로 설치한 뒤 가상 모니터를 추가할 수 있습니다.
- 한국어·영어·중국어 간체·일본어와 라이트·다크 테마를 지원합니다.

## 텍스트·이미지 공유와 파일 보내기

클립보드 동기화를 켜면 양쪽 PC에서 텍스트와 이미지를 공유할 수 있습니다. 탐색기에서 파일을 복사할 때는 함께 제공되는 텍스트와 이미지를 차단해 파일 경로가 공유되지 않도록 합니다.

왼쪽 아래 **파일 관리**에서 탭은 원격 PC를 기준으로 합니다. 제목 옆 화살표가 실제 전송 방향을 표시합니다. 파일을 선택하거나 원격 화면을 조작해도 관리창은 열려 있습니다.

- **받은 파일**에서 **파일 보내기**를 누르거나 내 PC의 탐색기에서 관리창 또는 뷰어로 파일을 끌어 놓으세요. 원격 PC가 받은 파일과 전송 결과가 여기에 표시됩니다.
- **보낸 파일**에서 **파일 선택**을 누르면 원격 PC에 선택창이 열립니다. 여기서 고른 파일 한 개가 내 PC로 전송됩니다. 두 PC 모두 이 기능을 지원해야 합니다. 폴더 아이콘으로 내 PC의 수신 폴더를 열 수 있습니다.

양쪽 모두 현재 연결의 전송 기록만 표시합니다. 일반 파일 한 개당 최대 **10 GiB**까지 별도 TLS 1.3 연결로 전송합니다. 심볼릭 링크와 재분석 지점을 차단하고 SHA-256이 일치하면 저장합니다.

**제어를 승인하면 접속자가 추가 승인 없이 파일을 보내거나 원격 화면에서 파일을 선택해 가져올 수 있습니다.** 설치된 Windows 서비스가 받는 파일의 기본 저장 위치는 로그인한 사용자의 다운로드 폴더 아래 TailnetDesk 폴더입니다. 파일은 자동 실행되지 않습니다. 화면만 공유할 때는 보기 전용 모드를 사용하세요.

## 호스트와 서비스 설정

기본값은 **매번 확인**입니다. 재접속 때 인증을 유지하려면 아래 순서로 설정하세요.

1. 제어받는 PC에서 **설정 → 호스트 보안 → 24시간 인증 유지 → 허용**을 선택하세요. **원격 허용**도 켜져 있어야 합니다.
2. 접속하는 PC의 연결 창에서 **24시간 인증 유지**를 선택하세요.
3. 승인 방식이면 제어받는 PC의 승인 창에서도 **24시간 인증 유지 허용**을 선택하세요. 무인 접속은 PIN 인증에 성공해야 저장됩니다.

앱을 다시 실행하거나 재접속해도 처음 정한 만료 시각이 유지됩니다. 보기 전용으로 승인한 권한으로는 제어할 수 없습니다. 호스트는 기기별로 철회할 수 있고, 매번 확인으로 전환하거나 원격 허용을 끄거나 PIN을 변경·해제하면 기존 기억이 모두 무효가 됩니다. 뷰어에서도 로컬 기억을 삭제할 수 있습니다. 현재 연결은 별도로 종료하세요.

Windows 서비스는 활성 콘솔에서 LocalSystem 워커를 실행합니다. 무인 접속을 설정하면 재부팅 후에도 연결할 수 있습니다. Windows 서비스가 설치되어 있으면 승인된 제어 세션에서 UAC 보안 화면 원격 제어가 기본으로 켜져 있으며, **설정 → 호스트 보안 → UAC 보안 화면 원격 제어**에서 언제든 켜거나 끌 수 있습니다. 끄면 UAC 창이 열릴 때 화면을 가리고 입력을 일시 중지합니다. 보기 전용 세션, 클립보드 동기화, 파일 전송은 보안 데스크톱에서 항상 차단됩니다.

**설치 시 선택적 Windows 정책을 켜기 전에 적용 범위를 확인하세요.** **Ctrl+Alt+Del** 전송을 위한 선택적 Windows 정책을 켜면 다른 앱의 서비스를 포함해 이 PC의 모든 서비스가 해당 키 조합을 요청할 수 있습니다.

![호스트의 원격 허용과 인증 방식을 관리하는 보안 설정](docs/screenshots/tailnet-desk-settings.png)

연결 중에는 화면이 꺼지지 않도록 유지하고, 유휴 상태나 절전에서 돌아오면 화면 복구를 자동으로 시도합니다. 호스트가 깨어 있고 Tailscale에 연결되어 있어야 합니다.

## 오용 방지 및 개인정보 보호

본인 소유이거나 명시적인 제어 허가를 받은 PC에서만 사용하세요. 호스트 사용자에게 연결 사실을 알리고 연결 종료 의사를 존중하세요. 몰래 설치하거나 감시 목적으로 사용해서는 안 됩니다.

- TailnetDesk는 Tailscale에서 TLS 1.3으로 통신합니다. 사용 통계를 수집하지 않으며 별도의 외부 중계 서버를 운영하지 않습니다. 네트워크 상황에 따라 암호화된 패킷이 [Tailscale의 DERP 중계 서버](https://tailscale.com/docs/reference/derp-servers)를 거칠 수 있습니다.
- 설정과 신뢰한 지문, 빠른 액션은 로컬 PC에 저장합니다. 저장된 호스트 인증 정보는 Windows DPAPI로 보호합니다. 신뢰하는 상대와만 클립보드를 공유하세요.
- 권한 범위와 비공개 보안 제보 방법은 [보안 정책](SECURITY.md)을 확인하세요.

## 소스에서 빌드하기

Windows x64에 Rust 1.92 이상(MSVC), Visual Studio C++ 빌드 도구, Windows SDK, WebView2, Node.js 22 이상과 npm을 설치합니다. 정책 검사에는 Python 3.11 이상이 필요합니다. 저장소 루트에서 다음 명령을 실행하세요.

```powershell
npm ci --ignore-scripts
cargo test --workspace --locked
npm run tauri -- build --bundles nsis
```

Tauri가 빌드 전에 서비스를 컴파일합니다. 설치 파일은 `target/release/bundle/nsis/`에 생성됩니다. 전체 검증 절차는 [기여 가이드](CONTRIBUTING.md), 버전별 소식은 [변경 내역](CHANGELOG.md)을 참고하세요.

## 라이선스

Copyright © 2026 shrimpdev.

[GNU GPL-3.0-only](LICENSE) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
