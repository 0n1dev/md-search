import os, random, sys
root = sys.argv[1]; n = int(sys.argv[2]); random.seed(1)
ko = "검색 엔진 색인 문서 참조 링크 설계 성능 회의 배포 데이터 구조 알고리즘 한국어 형태소 분석 서버 클라이언트 캐시 메모리 디스크 파일 변경 감지 동기화".split()
en = "rust tantivy index search query segment merge commit reader writer token bigram latency throughput cache".split()
for i in range(n):
    d = os.path.join(root, f"area{i%20}", f"sub{i%7}"); os.makedirs(d, exist_ok=True)
    links = " ".join(f"[[note {random.randrange(n)}]]" for _ in range(5))
    paras = []
    for _ in range(12):
        words = [random.choice(ko + en) + random.choice(["", "를", "은", "의", "에서", ""]) for _ in range(25)]
        words.append(str(random.randrange(10000)))
        paras.append(" ".join(words))
    body = f"---\ntags: [t{i%50}]\n---\n# note {i}\n\n" + "\n\n".join(paras) + f"\n\n## 참조\n{links}\n"
    open(os.path.join(d, f"note {i}.md"), "w", encoding="utf-8").write(body)
