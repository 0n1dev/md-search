# md-search (`mds`)

markdown 노트에서 **질문에 답이 되는 섹션**을 찾아 주는 검색기 (Rust + Tantivy).
Claude Code가 Bash로 실행해 결과를 읽는 용도를 기준으로 설계했다.

- 한글·영어·숫자 검색 (한글은 2글자 단위 bigram이라 형태소 사전이 필요 없음: "검색기"로 "검색기를"도 찾음)
- 결과 단위는 **섹션**(제목 기준, 긴 섹션은 약 1200자 단위로 분할). 원문 markdown 그대로 출력
- 문서 간 참조: `[[위키링크]]`, `[[노트#제목|별칭]]`, `[텍스트](상대경로.md)`, frontmatter `id` / `aliases`
- 증분 색인: 바뀐 파일만 다시 색인. 링크는 키로 저장하므로 한 문서를 고쳐도 다른 문서는 다시 색인하지 않음

설계·동작·스키마·성능의 상세 명세는 [SPEC.md](SPEC.md)에 있다.

## 빌드

```
cargo build --release      # target/release/mds.exe
```

## 사용법

노트 폴더는 `-r <폴더>` → 환경변수 `MDS_ROOT` → 현재 폴더 순서로 정한다. 항상 같은 폴더를 쓴다면
`MDS_ROOT`를 설정해 두면 어디서 실행해도 된다.

```
mds search 색인 속도 tantivy                 # 질문 키워드 (OR + BM25 랭킹)
mds search -q "색인 속도" -q "indexing performance"   # 여러 표현을 한 번에 검색, 결과는 순위 합산
mds search -n 3 -t rust 커밋                 # 3개만, rust 태그만
mds search -b 검색기                          # 사람이 보기 좋은 한 줄 요약
mds search --syntax '"검색 엔진" -캐시'        # 문법 모드: AND, "구문", -제외, title:x
mds read search-design                       # 노트 전체 + 참조하는 문서 + 참조받는 문서
mds links <노트>  /  mds backlinks <노트>  /  mds broken
mds status                                   # 노트 폴더, 인덱스 위치·크기, watch 실행 여부, 반영 대기 건수
mds index [--rebuild]                        # 수동 색인
mds watch [--log-file]                       # 파일 감시, 저장 즉시 반영
```

`<노트>` 자리에는 경로, 제목, `id`, 별칭 모두 쓸 수 있다. 모든 명령은 `--json`을 지원한다.

인덱스는 노트 폴더 밖 `%LOCALAPPDATA%\md-search\<폴더명>-<해시>\`에 저장된다(`MDS_DATA`로 변경 가능).
그래서 git 작업 트리를 더럽히지 않고 `git clean -fdx`에도 지워지지 않는다.

### 데이터가 자주 바뀔 때 (git pull 등)

검색은 색인 작업을 기다리지 않는다.
- `mds watch`가 실행 중이면: 검색은 동기화 없이 현재 인덱스를 바로 읽는다. watch는 낮은 CPU 우선순위로 돌며,
  git 작업 중(`.git/index.lock` 존재)에는 반영을 미뤘다가 끝난 뒤 한 번에 반영한다(pull 도중 노트가 잠시 빠지는 일 없음).
  30초마다 가볍게 전체를 점검하고, 쓰는 중이라 못 읽은 파일은 1초 뒤 다시 읽는다.
- watch가 없으면: 바뀐 파일이 64개 이하면 검색 전에 바로 반영(약 0.1초)하고, 그보다 많으면 낮은 우선순위의
  백그라운드 프로세스에 재색인을 맡기고 현재 인덱스로 즉시 답한다(결과 맨 위에 안내 문구 표시).

실측 (5,000 노트, 다른 사람이 1,000개 수정·200 추가·100 삭제·100 이동을 push, pull하면서 검색 반복):

| | pull 중 검색 중간값 | 최대 | 반영 결과 |
|---|---|---|---|
| watch 실행 중 | 137ms | 564ms | pull 끝나고 2.5초 뒤 정확히 반영 |
| watch 없음 | 154ms | 309ms | 백그라운드 재색인으로 반영 |

재현: `scripts/git_sim.sh target/release/mds.exe testdata/git watch|nowatch`

## 노트 형식

```markdown
---
id: search-design          # 바뀌지 않는 ID: [[search-design]]으로 참조하면 파일명이 바뀌어도 링크 유지
title: 검색기 설계          # 없으면 첫 H1, 그것도 없으면 파일명
tags: [rust, 검색]
aliases: [설계 문서]
---
# 검색기 설계
본문 #인라인태그 [[다른 노트]] [상대 링크](../a.md#제목)
```

숨김 폴더(`.git`, `.obsidian` 등), 노트 폴더 안의 `.gitignore` / `.ignore` / `.mdsignore`에 걸린 파일, 8MB를 넘는 파일은 제외한다.
노트 폴더 바깥(상위 폴더)의 `.gitignore`와 git 전역 설정은 적용하지 않는다.

## Claude Code에서 쓰기

`CLAUDE.md`에 다음을 넣는다(경로는 환경에 맞게 수정):

```markdown
## 노트 검색 (mds)
사용자 질문이 노트(D:\notes)에 있는 지식과 관련 있으면 답하기 전에 검색할 것:
- `D:\md-search\target\release\mds.exe -r D:\notes search -q "<핵심어>" -q "<동의어/영어 표현>"`
- 문장 대신 핵심 명사·식별자·숫자를 넣고, 한글/영어 이름이 다르면 둘 다 넣을 것
- 결과가 약하면 다른 표현으로 2~3번 재검색
- 전체 맥락이 필요하면 `mds read <경로|id>`, 결과의 links_to / backlinks를 따라가 읽을 것
- 답변에는 근거로 쓴 노트의 `경로:줄`을 밝힐 것
```

## 성능 (3만 문서, 섹션 6만 개, 16코어 Windows, D: 드라이브)

| 작업 | 시간 |
|---|---|
| 전체 색인 | 4.7~5.0초 (이 중 약 3초는 파일 3만 개 열기: Windows Defender 실시간 검사) |
| 변경 없는 동기화 | 0.07초 |
| 1개 수정 후 동기화 | 0.1초 |
| 300개 수정 후 동기화 | 1.0초 |
| watch: 수정 반영 | 0.05초 |
| 검색 (자동 동기화 + 프로세스 시작 포함) | 0.22초 |
| 인덱스 크기 | 87MB |

속도를 위해 정한 것들:
- 인덱스 쓰기에서 fsync(디스크 강제 기록)를 생략한다(`src/directory.rs`). Windows에서는 fsync 한 번이 수십 ms이고
  커밋마다 10번 넘게 일어난다. 인덱스는 md 파일로 언제든 다시 만들 수 있는 캐시이므로, 정전 등으로 손상되면
  열 때 감지해서 자동으로 다시 만든다.
- 파일 식별은 경로의 xxh3 해시(숫자)로 한다. 변경 감지 때 문자열 사전 조회가 없다.
- 색인 스레드는 기본 4개다(`MDS_THREADS`로 변경 가능). 병목이 파일 읽기라 스레드를 늘려도 빨라지지 않고,
  세그먼트만 늘어나 병합 대기가 생긴다.
- 전체 색인을 더 빠르게 하려면 노트 폴더를 Defender 검사 예외에 추가한다(관리자 권한 필요, 보안 판단은 직접).
- `RUST_LOG=debug mds index`로 구간별 소요 시간을 볼 수 있다.

## 구조

| 파일 | 역할 |
|---|---|
| `src/tokenizer.rs` | 영문/숫자 단어 + 한중일 bigram 토크나이저 |
| `src/parser.rs` | frontmatter, 섹션 분할, 태그, 링크 추출 |
| `src/links.rs` | 링크 키(`name:` / `path:`)와 문서가 응답하는 키(ident) |
| `src/store.rs` | Tantivy 스키마, 증분 동기화, 질문 검색, 링크 조회 |
| `src/watcher.rs` | 동기화, 커밋 재시도, 파일 감시 |
| `src/directory.rs` | fsync를 생략하는 Tantivy 디렉토리 |

테스트 데이터: `testdata/notes`(예제), `testdata/bench`(3만 건, `python scripts/gen_md.py testdata/bench 30000`로 생성, git 제외).
