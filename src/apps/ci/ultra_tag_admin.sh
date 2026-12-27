#!/usr/bin/env bash
# One-time bootstrap for a pre-reviewed release team. No cloud or secret writes.
set -euo pipefail
export GH_HOST=github.com
repo=boxlite-ai/boxlite
team=ultra-publishers
env_name=cp-build
pattern='ultra-v*'
case ${1:-plan} in
  plan|apply) mode=${1:-plan} ;;
  *) echo 'Usage: bash ultra_tag_admin.sh [plan|apply]' >&2; exit 2 ;;
esac
[[ $# -le 1 ]] || exit 2

stop() { echo "$1" >&2; exit 1; }
api() { gh api --hostname github.com "$@"; }
post() {
  local verb=$1 path=$2 body=$3
  echo "$verb $path"
  if [[ $mode == apply ]]; then
    api --method "$verb" "$path" --input - --silent <<<"$body"
  else
    jq . <<<"$body"
  fi
}

api "repos/$repo" | jq -e '.permissions.admin == true' >/dev/null || stop 'Repository admin access required.'
team_id=$(api "orgs/boxlite-ai/teams/$team" | jq -er 'select(.privacy=="closed") | .id | numbers')
echo "Review everyone allowed to create $pattern in $repo"
api "orgs/boxlite-ai/teams/$team/members" --paginate --jq '.[].login'
api "repos/$repo/git/matching-refs/tags/ultra-v" | jq -e 'length == 0' >/dev/null ||
  stop 'Existing ultra version tags need manual review.'
api "repos/$repo/rulesets?includes_parents=true&per_page=100" --paginate --slurp |
  jq -e 'all(.[][]; .target != "tag")' >/dev/null || stop 'Review existing tag rules. No rules were changed.'
api "repos/$repo/environments?per_page=100" --paginate --slurp |
  jq -e 'all(.[].environments[]; (.name | ascii_downcase) != "cp-build")' >/dev/null ||
  stop 'Review existing cp-build environment. It will not be overwritten.'

# Bypass applies to an entire ruleset, so keep update/delete in a separate one.
base=$(jq -n --arg ref "refs/tags/$pattern" '{
  target:"tag", enforcement:"active", conditions:{ref_name:{include:[$ref],exclude:[]}}
}')
post POST "repos/$repo/rulesets" "$(jq '. + {
  name:"ultra-version-creators",rules:[{type:"creation"}],
  bypass_actors:[{actor_type:"Team",actor_id:$id,bypass_mode:"always"}]
}' --argjson id "$team_id" <<<"$base")"
post POST "repos/$repo/rulesets" "$(jq '. + {
  name:"ultra-version-immutable",rules:[{type:"update"},{type:"deletion"}],bypass_actors:[]
}' <<<"$base")"
post PUT "repos/$repo/environments/$env_name" '{
  "deployment_branch_policy":{"protected_branches":false,"custom_branch_policies":true}
}'
post POST "repos/$repo/environments/$env_name/deployment-branch-policies" \
  "$(jq -n --arg tag "$pattern" '{type:"tag",name:$tag}')"

if [[ $mode == apply ]]; then
  api "repos/$repo/environments/$env_name/deployment-branch-policies" |
    jq -e --arg tag "$pattern" '.total_count == 1 and .branch_policies[0].type=="tag" and .branch_policies[0].name==$tag' >/dev/null
  echo 'Tag policy installed. Verify both rulesets before enabling the private builder.'
fi
