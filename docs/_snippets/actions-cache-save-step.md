# Save the cache even when a test failed. Same path list as the restore: it is
# part of the cache's identity.
- uses: actions/cache/save@v6
  if: always()
  with:
    path: |
      .rstest_cache
      !.rstest_cache/replay
    key: ${{ steps.rstest-cache.outputs.cache-primary-key }}
