<div align="center">

<img src="ui/assets/icon.svg" width="84" alt="TailnetDesk" />

# TailnetDesk

같은 Tailscale 네트워크에 있는 Windows PC를 제어하고 여러 모니터를 원하는 위치에 배치하세요.

[![Download — shrimpdev.win](https://img.shields.io/badge/Download-shrimpdev.win-087f75)](https://shrimpdev.win/ko/programs/tailnet-desk/)
[![Checks](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml/badge.svg)](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml)
[![License — GPL-3.0-only](https://img.shields.io/badge/License-GPL--3.0--only-365a92)](LICENSE)
[![Version — 1.0.0](https://img.shields.io/badge/Version-1.0.0-365a92)](https://shrimpdev.win/ko/programs/tailnet-desk/)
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

## 다운로드 및 설치

공식 사이트에서 원하는 언어를 선택해 Windows 10/11 x64 설치 파일을 받으세요.

[English](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어](https://shrimpdev.win/ko/programs/tailnet-desk/) · [简体中文](https://shrimpdev.win/zh/programs/tailnet-desk/) · [日本語](https://shrimpdev.win/ja/programs/tailnet-desk/)

1. 두 PC에 Tailscale과 TailnetDesk를 설치하고 같은 테일넷에 로그인합니다.
2. **호스트**(제어받을 PC)에서 **설정 → 호스트 보안 → 원격 허용**을 켭니다. 기본값은 꺼짐입니다. 필요하면 **방화벽 규칙**을 켜세요. 앱이 Windows 방화벽 COM API를 통해 Tailscale 주소 대역과 호스트 포트에 맞춰 규칙을 자동으로 설정합니다.
3. **뷰어**(지금 사용하는 PC)에서 호스트를 선택합니다. 처음 연결할 때 호스트에 표시된 SHA-256 지문과 비교한 뒤 신뢰를 승인하세요. 앱이 최초 지문을 저장하고(TOFU) 이후 지문이 바뀌면 연결을 중단합니다.
4. 호스트에서 연결 요청을 승인합니다. 자리를 비운 동안 접속하려면 호스트 소유자가 미리 무인 PIN을 설정할 수 있습니다. 앱이나 호스트의 시스템 트레이에서 연결을 끊을 수 있습니다. 새 연결도 막으려면 원격 허용을 끄세요.

## 여러 모니터 배치하기

원하는 모니터만 골라 별도 창으로 분리하고 자석 스냅으로 창 가장자리를 맞출 수 있습니다. 한 창에 모아 보려면 큰 화면 옆에 두 화면을 쌓는 1/(1/1), 위 한 화면과 아래 세 열, 2×2 등 스플릿 템플릿을 선택하세요.

경계선을 끌면 영역 크기가 바뀝니다. **모니터 배지를 다른 영역에 끌어 놓으면 크기를 유지한 채 두 화면의 위치만 바뀝니다.** 배지를 두 번 클릭하면 주 영역과 바로 교환합니다.

![모니터 배지로 화면을 교환하고 경계선으로 영역 크기를 조절하는 스플릿 뷰어](docs/screenshots/tailnet-desk-viewer-split.png)

- **브라우저 탭을 가리지 않게 설정하세요.** 반투명 상단 툴바의 **툴바 편집**에서 **클릭으로만 툴바 열기**를 켜면 마우스가 위쪽 가장자리에 닿아도 툴바가 열리지 않습니다. 상단 중앙 손잡이를 클릭하거나 **Ctrl+Alt+Home**을 누르면 열립니다.
- **빠른 액션 독**에서 창 전환이나 작업 관리자 열기처럼 자주 쓰는 명령을 실행할 수 있습니다.
- **모니터가 없는 PC**에서는 호스트에 MttVDD 드라이버를 별도로 설치한 뒤 가상 모니터를 추가할 수 있습니다.
- 한국어·영어·중국어 간체·일본어와 라이트·다크 테마를 지원합니다.

## 텍스트·이미지 공유와 파일 보내기

클립보드 동기화를 켜면 양쪽 PC에서 텍스트와 이미지를 공유할 수 있습니다. 탐색기에서 파일을 복사할 때는 함께 제공되는 텍스트와 이미지를 차단해 파일 경로가 공유되지 않도록 합니다.

뷰어에서 **파일 보내기**를 한 번 클릭해 파일을 고르거나 파일을 뷰어 창에 끌어 놓으세요. 일반 파일을 한 개당 최대 **10 GiB**까지 호스트로 보낼 수 있습니다. 별도 TLS 1.3 스트림으로 전송하며 심볼릭 링크와 재분석 지점을 차단합니다. SHA-256이 일치해야 최종 파일로 저장합니다.

**제어를 승인하면 파일별 추가 승인 없이 파일을 받을 수 있습니다.** 기본 저장 위치는 호스트 사용자의 다운로드 폴더 아래 TailnetDesk 폴더입니다. 받은 파일은 자동 실행되지 않습니다. 화면만 보여 줄 때는 보기 전용 모드를 사용하세요.

## 호스트와 서비스 설정

Windows 서비스는 활성 콘솔에서 LocalSystem 워커를 실행합니다. 무인 접속을 설정하면 재부팅 후에도 연결할 수 있습니다. 로그인·잠금 화면(Winlogon)과 UAC 보안 화면을 제어하려면 설치 시 권한을 허용해야 합니다. 보안 데스크톱에서는 클립보드와 파일 전송이 중단됩니다.

**설치 중 서비스 권한을 허용하기 전에 적용 범위를 확인하세요.** **Ctrl+Alt+Del** 전송을 위한 Windows 정책을 켜면 다른 앱의 서비스를 포함해 이 PC의 모든 서비스가 해당 키 조합을 요청할 수 있습니다.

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
