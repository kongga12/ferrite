#!/usr/bin/env bash
# 예약 실행이 실패·취소되면 이슈로 알린다. 같은 워크플로의 열린 알림 이슈가 있으면 거기에 댓글을 단다
# (실패가 이어져도 이슈가 쌓이지 않게). 예약 실행이 다시 성공하면 그 이슈에 성공을 적고 닫는다(사람이 잊고
# 남기는 이슈가 없게). 예약 실행은 아무도 보지 않아 실패를 모르고 지나갔다(2026-11-08·11-15 실패, 11-29 취소).
#
# 사용: RUN_ID=<실행 번호> [DRY_RUN=true] [GH_REPO=owner/name] scheduled_alert.sh
#   DRY_RUN=true면 이슈를 바꾸지 않고 할 일(제목·본문)만 찍는다(로컬·수동 시험용).
#   JSON은 gh의 --jq로 읽는다(따로 jq가 없어도 된다).
set -euo pipefail

: "${RUN_ID:?RUN_ID가 필요합니다}"
dry_run=${DRY_RUN:-false}

title="예약 실행 실패: $(gh run view "$RUN_ID" --json name --jq .name)"
conclusion=$(gh run view "$RUN_ID" --json conclusion --jq .conclusion)
# 제목이 꼭 같은 열린 이슈(검색은 낱말로 맞추므로 다시 견준다).
issue=$(gh issue list --state open --search "in:title \"$title\"" --json number,title \
  --jq "map(select(.title == \"$title\")) | first | .number // empty")

if [[ "$conclusion" == "success" ]]; then
  [[ -z "$issue" ]] && { echo "열린 알림 이슈가 없어 할 일이 없습니다"; exit 0; }
  body=$(gh run view "$RUN_ID" --json url,createdAt,headSha --jq \
    '"\(.createdAt) 예약 실행이 다시 성공해 닫습니다.\n\n- 실행: \(.url)\n- 커밋: \(.headSha)"')
  if [[ "$dry_run" == "true" ]]; then
    printf '닫을 이슈: #%s (%s)\n%s\n' "$issue" "$title" "$body"
  else
    gh issue close "$issue" --comment "$body"
  fi
  exit 0
fi

# 실패·취소된 작업만 적는다(성공·건너뜀은 뺀다).
body=$(gh run view "$RUN_ID" --json conclusion,url,createdAt,headSha,jobs --jq '
  "\(.createdAt) 예약 실행이 `\(.conclusion)`로 끝났습니다.\n\n- 실행: \(.url)\n- 커밋: \(.headSha)\n\n끝나지 못한 작업:\n"
  + ([.jobs[] | select(.conclusion != "success" and .conclusion != "skipped") | "- \(.name): \(.conclusion)"]
     | if length == 0 then "(없음)" else join("\n") end)')

if [[ "$dry_run" == "true" ]]; then
  printf '%s: %s\n%s\n' "${issue:+댓글 달 이슈 #$issue}" "$title" "$body" | sed '1s/^: /새 이슈: /'
  exit 0
fi

if [[ -n "$issue" ]]; then
  gh issue comment "$issue" --body "$body"
else
  gh issue create --title "$title" --body "$body"
fi
