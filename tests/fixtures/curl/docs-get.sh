# From an API's docs: list repositories.
curl -sSL \
  -H "Accept: application/vnd.github+json" \
  -H "Authorization: Bearer $GITHUB_TOKEN" \
  -H "X-GitHub-Api-Version: 2022-11-28" \
  -G "https://api.github.com/user/repos" \
  --data-urlencode "affiliation=owner,collaborator" \
  -d per_page=50 | jq '.[].full_name'
