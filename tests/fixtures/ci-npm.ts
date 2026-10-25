console.info(
  JSON.stringify({
    args: process.argv.slice(2),
    group: process.env.CI_REPORT_GROUP,
    directory: process.env.CI_REPORT_DIR,
  }),
);
process.exitCode = Number(process.env.CI_FIXTURE_EXIT_CODE ?? 0);
