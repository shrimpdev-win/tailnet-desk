<div align="center">

<img src="ui/assets/icon.svg" width="84" alt="TailnetDesk" />

# TailnetDesk

같은 Tailscale 네트워크에서 연결할 Windows PC를 직접 고르고, 여러 모니터를 나란히 보며 제어하세요. 별도의 TailnetDesk 계정이나 자체 중계 서버는 필요 없습니다.

[![Download — shrimpdev.win](https://img.shields.io/badge/Download-shrimpdev.win-087f75)](https://shrimpdev.win/ko/programs/tailnet-desk/)
[![Checks](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml/badge.svg)](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml)
[![License — GPL-3.0-only](https://img.shields.io/badge/License-GPL--3.0--only-365a92)](LICENSE)
[![Version — 1.4.3](https://img.shields.io/badge/Version-1.4.3-365a92)](https://shrimpdev.win/ko/programs/tailnet-desk/)
![Stack — Tauri 2 · Rust](https://img.shields.io/badge/Stack-Tauri_2_%C2%B7_Rust-485260)
![Platform — Windows 10/11 x64](https://img.shields.io/badge/Platform-Windows_10%2F11_x64-485260)
![Languages — KO · EN · ZH · JA](https://img.shields.io/badge/Languages-KO_%C2%B7_EN_%C2%B7_ZH_%C2%B7_JA-485260)

**[공식 사이트 및 Windows 다운로드 (shrimpdev.win)](https://shrimpdev.win/ko/programs/tailnet-desk/)**

[English](README.md) | **한국어** | [日本語](README.ja.md) | [简体中文](README.zh.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/01-launcher-dark-ko.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/02-launcher-light-ko.png" />
  <img src="docs/screenshots/02-launcher-light-ko.png" alt="같은 Tailscale 네트워크의 PC 목록과 연결 상태를 표시하는 TailnetDesk 1.4.0 시작 화면" />
</picture>

</div>

## TailnetDesk 핵심 보안 6가지

처음 설치하면 **원격 허용은 꺼져 있습니다.** 누가 어떤 방식으로 접속할지 직접 정할 수 있습니다. Windows 10/11 Home과 Pro 모두에서 원격 제어를 받거나 다른 PC에 연결할 수 있습니다.

![연결 지문, 오프라인 OTP, 태그 규칙, 설정 잠금, 화면 보호, 파일 전송 확인을 한눈에 보는 보안 요약](docs/screenshots/sec-card-summary-ko.png)

1. **Tailscale 전용 TLS 1.3 & TOFU 지문 고정.** 검증된 Tailscale IPv4 대역(`100.64.0.0/10`, `TCP 41730`)에서만 연결을 받으며 LAN·공인 IP·외부 공유 노드·서브넷 라우터를 차단합니다. 모든 세션은 **TLS 1.3**으로 종단 암호화되고 최초 신뢰 시 호스트의 **SHA-256 보안 지문**을 고정(TOFU)해, 지문이 변경되면 인증 단계 전에 즉시 연결을 중단합니다.
2. **오프라인 OTP 2차 인증 & 보기 전용 1회용 코드.** 실시간 승인, 무인 **PIN만**, **PIN + OTP**, **OTP 단독** 중 원하는 방식을 선택할 수 있습니다. 표준 오프라인 인증 앱으로 클라우드 서버 없이 2차 인증을 설정하며, 사용 즉시 폐기되는 만료형 **1회용 접속 코드**(선택적 **보기 전용** 제한 포함, 24시간 인증 유지 저장 불가)도 발급할 수 있습니다.
3. **Tailscale 태그 제한.** **설정 → 기기 관리**에서 원하는 태그를 하나씩 등록하고 규칙마다 켜거나 끌 수 있습니다. 허용 규칙이 켜져 있으면 그중 하나 이상과 일치한 PC만 목록에 표시되고 양방향으로 연결할 수 있습니다. 차단 규칙과도 일치하면 차단이 우선합니다. 기기별 승인과 인증 규칙은 그대로 적용됩니다.
4. **설정 잠금 & Windows Hello 소유자 본인 확인.** PIN이나 OTP로 호스트 보안 설정 변경을 잠그고, 원격 세션 중 설정 접근 범위를 **모든 PC / 신뢰 PC만 / 신뢰 PC + OTP / 허용 안 함** 4단계로 통제합니다. 보호 설정을 초기화하려면 **Windows Hello 또는 Windows 비밀번호 본인 확인**이 필요하며 원격 연결 중에는 복구가 차단됩니다.
5. **호스트 화면 가리기 & 즉시 일시 중지.** 원격 작업 중 호스트의 물리 모니터를 검게 가려 주변 시선을 차단하고(호스트 사전 허용 필요), 현장 PC에서 **`Ctrl+Alt+Shift+Esc`**로 즉시 해제하거나 세션 종료·UAC 전환 시 자동으로 복원합니다. **`Ctrl+Alt+Shift+P`** 한 번으로 연결을 유지한 채 화면·입력·클립보드·파일 전송을 즉시 멈출 수 있으며, 항상 보이는 **내 PC에 연결 중** 배너가 일시 중지 미확인 상태를 바로 경고해 재시도나 원클릭 연결 끊기를 돕습니다.
6. **명시적 파일 확인 전송 & PC별 암호화 보안 기록.** 자동 클립보드 동기화나 **`Ctrl+V`**로는 로컬 파일이 절대 무음 전송되지 않습니다. **클립보드 → 복사한 파일 보내기**에서 받는 PC와 정확한 파일명을 확인한 뒤에만 전송하며, 접힌 툴바는 파일명과 복사 내용을 화면에 노출하지 않습니다. 로컬에 암호화 저장되는 **보안 기록**은 **PC별** 또는 **시간순**으로 조회하고 기본 IP 마스킹과 원클릭 차단을 지원합니다.

![오프라인 6자리 OTP 인증 화면, QR 등록 및 만료형 보기 전용 1회용 접속 코드](docs/screenshots/sec-card-02-otp-auth-ko.png)

![설정 → 기기 관리에서 직접 선택한 Tailscale 태그를 등록하고 허용 또는 차단을 정하는 화면](docs/screenshots/sec-card-03-tag-access-ko.png)

## 멀티 모니터 작업 공간 & 적응형 스트리밍

원격 PC의 모니터 최대 4대를 한 창에 분할해 배치하거나 별도 창으로 분리해 자석 스냅으로 맞출 수 있습니다.

![분할 패널과 분리 창 사이 모니터 간 직접 드래그 및 접이식 분할 모니터 바](docs/screenshots/card-01-multimonitor-ko.png)

- **원격 모니터 간 창·아이콘 직접 드래그.** 마우스 왼쪽 버튼을 누른 채 같은 원격 PC의 **분할 보기** 패널 사이는 물론 **별도로 분리한 뷰어 창** 사이로 창과 바탕화면 아이콘을 그대로 끌어 옮길 수 있습니다. 분할선이나 검은 여백을 지나도 드래그가 풀리지 않으며 Windows 자동 배치(Snap)를 켜 둔 채 사용할 수 있습니다.
- **분할 모니터 바 접기 & 깔끔한 1:1 가장자리.** **모니터 바 접기**를 켜면 각 분할 화면 아래에 작은 손잡이만 남기고 클릭 시 조작 막대가 열립니다(원하면 **모니터 바 항상 표시** 고정 가능). **원본 1:1** 보기에서 분할선이 원격 창의 스크롤바를 가리지 않습니다.
- **빠른 검색 (`Ctrl+Alt+Space`).** 상단 툴바를 최소화해 숨겨 둔 로컬 뷰어 도구(**화질**, **배율**, **파일 관리**, **클립보드**, **원격 해상도**, **4K 확대 렌즈**, **창 옮기기**)를 키보드 검색으로 즉시 실행합니다. 원격 PC 액션과 혼동되지 않게 **`로컬 뷰어`** 배지로 명확히 구분합니다.
- **PC별 화질 기억 & 최소화 자동 절전.** **이 PC의 화질 기억**으로 PC마다 알맞은 시작 화질을 저장해 두고, **자동** 화질은 지연 변화에 맞춰 자연스럽게 조절하며 느린 하드웨어 인코더는 소프트웨어 H.264로 자동 전환합니다. **최소화 시 전송 줄이기**(기본 켜짐, **설정 → 화면 · 언어**)로 모든 뷰어 창이 최소화되면 전송을 자동으로 줄여 CPU·GPU·대역폭을 절약하고 복원 즉시 새 화면을 요청합니다.
- **분리형 실시간 성능 HUD.** 성능 정보를 툴바에서 분리해 왕복 시간(RTT), 뷰어 대기 시간, 요청·수신 FPS, 영상 수신 속도를 한눈에 확인합니다.

![PC별 화질 기억, 최소화 자동 절전 및 분리형 실시간 성능 HUD](docs/screenshots/card-02-adaptive-perf-ko.png)

### 일상을 편하게 만드는 추가 작업 도구

- **원격 앱의 활성 창 옮기기 (`F8`).** 다른 모니터에 있어 보이지 않는 활성 창까지 찾아 **Enter**로 현재 보고 있는 화면으로 바로 가져옵니다(**보기**·**실행 취소** 지원). 다른 화면의 영상을 켤 필요가 없으며, 보기 전용 세션·보안 화면·권한이 더 높은 앱·캡처 제한 창은 제외됩니다.
- **직관적인 분할 배치 편집.** 경계선을 끌어 칸 크기를 조절하고, **모니터 배지**를 경계선에 놓아 끼워 넣거나 다른 칸 중앙에 놓아 자리를 바꿉니다. 배지 더블클릭으로 주 영역과 교환하고 우클릭 메뉴에서 분리한 화면을 **다시 합치기**할 수 있습니다.
- **정밀 확인 & 집중 보기.** 필요할 때만 그려 유휴 부하가 없는 **4K 확대 렌즈**, 분할 화면 중 하나만 즉시 크게 보는 **확대**(`Ctrl+Alt+Z`), 보기 전용 세션에서도 위치를 가리키는 클릭 통과 **포인터 표시**를 지원합니다.
- **맞춤형 툴바·빠른 액션·가상 모니터.** **툴바 편집**에서 버튼 표시와 공통 단축키를 설정하고, **`Ctrl+Alt+Space → 편집`**에서 PC별 빠른 액션(정지 이미지 PNG·JPEG·WebP·ICO, 최대 5 MiB·각 변 4096px, 로컬에 64×64 PNG 사본 저장)을 꾸밀 수 있습니다. 모니터가 없는 호스트에는 별도 설치형 **MttVDD** 가상 디스플레이 드라이버를 추가할 수 있으며, 라이트·다크·시스템 테마와 한국어·영어·중국어 간체·일본어를 지원합니다.

## 다운로드 및 설치

공식 사이트에서 원하는 언어를 선택해 Windows 10/11 x64 설치 파일을 받으세요. *(Windows 설치 파일은 `shrimpdev.win` 공식 페이지에서만 배포하며, GitHub Releases에는 바이너리를 첨부하지 않습니다.)*

[English](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어](https://shrimpdev.win/ko/programs/tailnet-desk/) · [简体中文](https://shrimpdev.win/zh/programs/tailnet-desk/) · [日本語](https://shrimpdev.win/ja/programs/tailnet-desk/)

1. 두 PC에 Tailscale과 **TailnetDesk 1.4.3**을 설치하고 같은 테일넷에 로그인합니다.
2. **호스트**(제어받을 PC)에서 **설정 → 원격 수신 보안 → 원격 허용**을 켭니다(기본값 꺼짐). 필요하면 **방화벽 규칙**을 켜세요. 앱이 Windows 방화벽 COM API로 Tailscale 주소 대역과 호스트 포트에 맞춘 범위 한정 규칙을 자동 설정합니다.
3. **뷰어**(지금 사용하는 PC)에서 호스트를 선택하고 처음 연결 시 호스트에 표시된 **이 PC 보안 지문**(SHA-256)과 비교한 뒤 신뢰를 승인합니다. 최초 지문을 저장(TOFU)하고 이후 지문이 바뀌면 연결을 중단합니다.
4. 호스트에서 연결 요청을 승인하거나, 미리 무인 PIN·오프라인 OTP·만료형 1회용 접속 코드를 설정해 접속합니다. 앱이나 호스트 시스템 트레이에서 언제든 세션을 종료할 수 있으며, 새 연결을 막으려면 **원격 허용**을 끄세요.

**연결할 PC를 제한하려면** 이 PC의 **설정 → 기기 관리**에서 상대 PC에 이미 지정된 Tailscale 태그를 등록하세요. 규칙을 모두 꺼도 등록한 태그는 남습니다. 이 설정은 Tailscale의 태그나 다른 PC에서 보이는 네트워크 목록을 바꾸지 않습니다.

### 1.4.3에서 달라진 점

- **첫 드래그부터 창 맞춤 방지가 적용됩니다.** 제어받는 PC를 업데이트한 뒤 **툴바 편집 → 창 맞춤 방지**를 켜세요. 마우스 버튼을 놓거나 연결을 끊으면 Windows의 기존 창 맞춤 설정으로 돌아갑니다.

## 클립보드와 안전한 파일 전송

![Ctrl+Alt+Space 빠른 검색의 로컬 뷰어 도구와 클립보드 복사한 파일 보내기 확인 창](docs/screenshots/card-03-quick-search-clipboard-ko.png)

- **안전한 양방향 클립보드 동기화.** 텍스트와 이미지를 양방향으로 공유하며, 탐색기에서 파일을 복사할 때는 함께 제공되는 텍스트·이미지 형식을 차단해 파일 경로가 공유 클립보드에 섞이지 않게 합니다.
- **명시적 `복사한 파일 보내기` (무음 `Ctrl+V` 차단).** Windows 탐색기에서 복사한 일반 파일 최대 **8개**를 보내려면 **클립보드 → 복사한 파일 보내기**(또는 빠른 검색)에서 받는 PC, 파일 개수·용량, 정확한 파일명을 직접 확인한 뒤 전송합니다. 확인 전 클립보드가 바뀌면 전송이 자동 취소되며, 폴더·심볼릭 링크·재분석 지점·네트워크 공유 경로·위장 제어 문자가 포함된 파일명은 차단됩니다.
- **비공개 접힌 툴바.** 연결 중 툴바를 접어 두어도 전송 진행 상태와 클립보드 방향(**`복사 ↑`** / **`복사 ↓`**)만 표시하고, 파일명이나 복사 본문은 절대 화면에 노출하지 않습니다.
- **파일 관리 (`파일 보내기` / `파일 가져오기`).** 왼쪽 아래 **파일 관리**를 열어 둔 채 파일 보내기·드래그 앤 드롭 또는 **원격 파일 선택**으로 파일을 주고받을 수 있습니다. 일반 파일 개당 최대 **10 GiB**까지 별도 **TLS 1.3** 스트림으로 전송하며, 심볼릭 링크·재분석 지점을 거부하고 **SHA-256** 무결성 검증 후 저장하며 자동 실행하지 않습니다. 호스트 수신 알림에는 저장된 파일 크기가 바로 표시됩니다.

> **권한 안내:** 원격 제어를 승인하면 접속자가 별도 파일별 승인 창 없이 파일을 보내거나 원격 파일 선택창으로 가져올 수 있습니다. Windows 서비스로 수신한 파일은 비승격 사용자 컨텍스트로 로그인한 사용자의 다운로드 폴더 아래 `TailnetDesk` 폴더에 저장됩니다. 화면만 공유할 때는 **보기 전용** 모드를 사용하세요.

## 호스트 보호, Windows 서비스 및 메모리 안정화

![Ctrl+Alt+Shift+Esc 즉시 해제를 지원하는 호스트 물리 모니터 가리기 및 Ctrl+Alt+Shift+P 즉시 일시 중지](docs/screenshots/sec-card-05-privacy-curtain-ko.png)

![명시적 복사 파일 전송 확인과 기본 IP 마스킹·원클릭 차단을 지원하는 PC별 암호화 보안 기록](docs/screenshots/sec-card-06-transfer-audit-ko.png)

- **선택형 24시간 인증 유지.** 기본값은 **매번 확인**입니다. 고정 **24시간** 동안 인증을 유지하려면 호스트(**설정 → 원격 수신 보안 → 24시간 인증 유지 → 허용**)와 뷰어 양쪽에서 모두 선택해야 하며, **1회용 접속 코드**로는 24시간 인증 유지가 저장되지 않습니다. Windows 잠금·로그인 화면에서는 무인 인증(PIN 또는 OTP)이 여전히 필요합니다. **설정 → 기기 관리**에서 언제든 기기별 권한을 철회할 수 있으며, Windows 서비스 호스트에서는 해당 권한을 쓰는 활성 세션도 즉시 종료됩니다.
- **자동 잠금 & 원격 허용 자동 해제.** 마지막 연결이 끊기면 Windows 화면을 자동으로 잠그거나, 지정 시각에 **원격 허용 자동 해제**를 예약하고 **설정 → 기기 관리**에서 특정 PC를 **보기 전용**으로 제한할 수 있습니다.
- **Windows 서비스 & UAC 보안 화면 격리.** 네이티브 Rust Windows 서비스(활성 콘솔용 `LocalSystem` 워커)를 설치하면 재부팅 후 로그인 전 접속이 가능하며, **설정 → 원격 수신 보안 → UAC 보안 화면 원격 제어**에서 언제든 켜거나 끌 수 있습니다(끄면 UAC 창이 열릴 때 화면을 가리고 입력을 멈춥니다). 보기 전용 세션·클립보드 동기화·파일 전송은 보안 데스크톱에서 항상 차단됩니다.
- **선택적 `Ctrl+Alt+Del` (`SoftwareSASGeneration`) 정책 범위.** 설치 시 선택적 **Ctrl+Alt+Del** Windows 정책을 켜면 Session 0 Windows 서비스가 승인된 제어 세션을 대신해 해당 키 조합(`SendSAS`)을 전송하며, 이 PC의 다른 앱 서비스를 포함한 모든 서비스도 해당 키 조합을 요청할 수 있습니다. 활성화 전에 적용 범위를 확인하세요.
- **화면 복구 & 저메모리 대응.** 연결 중 화면 꺼짐을 방지하고 Windows 로그아웃 시 디스플레이 설정과 임시 가상 모니터를 깔끔하게 정리합니다. 호스트의 메모리가 부족하면 화면을 덜 자주 보내고, 여유가 거의 없으면 화면 전송을 잠시 멈춥니다. 연결이 유지되면 메모리가 확보되는 대로 최신 화면부터 다시 보냅니다(화면이 멈춰 있는 동안에는 클릭을 반복하지 마세요). 뷰어를 최소화하면 화면 처리에 쓰던 메모리를 일부 반환하고, 창을 다시 열면 새 화면을 요청합니다.

## 오용 방지, 개인정보 보호 및 정직한 범위

본인 소유이거나 명시적인 제어 허가를 받은 PC에서만 사용하세요. 호스트 사용자에게 연결 사실을 알리고 연결 종료 의사를 존중하세요. 몰래 설치하거나 감시 목적으로 사용해서는 안 됩니다.

- **외부 계정 0 · 자체 중계 서버 0 · 사용 통계 0.** TailnetDesk는 Tailscale 위에서 **TLS 1.3**으로 통신하며 사용 통계를 수집하지 않고 별도의 외부 중계 서버를 운영하지 않습니다. 직접 P2P 연결이 어려운 네트워크 환경에서는 이미 암호화된 패킷이 [Tailscale의 DERP 중계 서버](https://tailscale.com/docs/reference/derp-servers)를 경유할 수 있습니다.
- **로컬 전용 암호화 저장 & 강화된 런타임.** 설정·신뢰한 지문·TOTP 비밀키·기기 규칙·PC별 보안 기록은 로컬 PC에만 저장되며 계정별 **Windows DPAPI**로 보호합니다. 릴리스 빌드는 WebView2 초기화 전 `WEBVIEW2_*` 덮어쓰기 환경 변수를 제거합니다. 업데이트 확인은 **설정 → 정보**에서 직접 눌렀을 때만 동작하며 백그라운드 자동 통신을 하지 않습니다.
- **솔직한 한계 안내:**
  - **Windows 10/11 x64 전용**입니다(Home·Pro 모두 지원 / macOS·Linux·모바일·웹 미지원).
  - 두 PC 모두 **Tailscale** 설치 및 로그인이 필요합니다. TailnetDesk는 Tailscale Inc.와 무관한 독립 오픈소스 프로젝트입니다.
  - **오디오(소리)는 전달하지 않으며** 문서 작업·개발·PC 관리에 초점을 맞췄습니다(고속 게임 스트리밍 비권장).
  - 헤드리스 PC용 **MttVDD 가상 디스플레이** 드라이버는 설치 파일에 번들되지 않으며 별도 설치합니다.
  - **코드 서명 상태:** SignPath Foundation 무료 오픈소스 코드 서명 프로그램 지원을 **예정(`SignPath 예정`)** 중이며 현재 설치 파일은 아직 코드 서명 전 단계입니다.
- 권한 범위와 비공개 보안 제보 방법은 [보안 정책](SECURITY.md)을 확인하세요.

## 소스에서 빌드하기

Windows x64에 rustup(MSVC), Visual Studio C++ 빌드 도구, Windows SDK, WebView2, Node.js 22 이상과 npm을 설치합니다. 정책 검사에는 Python 3.11 이상이 필요합니다. 이 프로젝트에서는 [rust-toolchain.toml](rust-toolchain.toml)에 따라 Rust 1.101.0을 사용합니다. 최소 지원 버전은 1.92입니다. 저장소 루트에서 다음 명령을 실행하세요.

```powershell
npm ci --ignore-scripts
cargo test --workspace --locked
npm run build
```

`npm run build`는 서비스와 원본 NSIS 설치 파일을 `target/release/bundle/nsis/`에 생성·보존한 뒤, 이를 감싸 검증한 최종 설치 파일을 `target/release/bundle/modern/`에 배치합니다. 다시 빌드하지 않고 기존 결과물만 검증하려면 `npm run build -- -VerifyOnly`를 실행하세요. 전체 검증 절차는 [기여 가이드](CONTRIBUTING.md), 버전별 소식은 [변경 내역](CHANGELOG.md)을 참고하세요.

## 라이선스

Copyright © 2026 shrimpdev.

[GNU GPL-3.0-only](LICENSE) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
