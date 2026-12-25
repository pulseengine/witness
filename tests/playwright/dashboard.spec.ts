import { test, expect } from "@playwright/test";

test.describe("dashboard /", () => {
  test("title contains Overview and witness-viz", async ({ page }) => {
    await page.goto("/");
    await expect(page).toHaveTitle(/Overview/);
    await expect(page).toHaveTitle(/witness-viz/);
  });

  test("headline cards present with non-zero counts @smoke", async ({ page }) => {
    await page.goto("/");
    const cards = page.locator(".cards .card");
    await expect(cards).not.toHaveCount(0);

    // Decisions, Gap, Not verified are the first three cards.
    const labels = await cards.locator(".label").allTextContents();
    expect(labels).toEqual(
      expect.arrayContaining(["Decisions", "Gap", "Not verified (part of gap)"]),
    );

    for (const label of ["Decisions", "Gap", "Not verified (part of gap)"]) {
      const card = cards.filter({ has: page.locator(`.label:text-is("${label}")`) });
      const numText = (await card.locator(".num").textContent()) ?? "0";
      const num = Number(numText.trim());
      expect(num, `${label} card count`).toBeGreaterThan(0);
    }
  });

  test("verdict table has at least one row with non-empty gap cell", async ({ page }) => {
    await page.goto("/");
    const dataRows = page.locator("table tbody tr").filter({ hasNot: page.locator(".total-row") });
    const count = await dataRows.count();
    expect(count).toBeGreaterThan(0);

    const gapCells = page.locator("table tbody tr td.gap");
    const gapCount = await gapCells.count();
    expect(gapCount).toBeGreaterThan(0);

    let nonEmpty = 0;
    for (let i = 0; i < gapCount; i++) {
      const txt = (await gapCells.nth(i).textContent())?.trim() ?? "";
      if (txt.length > 0 && txt !== "0") nonEmpty++;
    }
    expect(nonEmpty, "at least one verdict has gap > 0").toBeGreaterThan(0);
  });

  test("each verdict row links to /verdict/{name}", async ({ page }) => {
    await page.goto("/");
    const verdictLinks = page.locator('table tbody tr a[href^="/verdict/"]');
    const count = await verdictLinks.count();
    expect(count).toBeGreaterThan(0);

    const firstHref = await verdictLinks.first().getAttribute("href");
    expect(firstHref).toMatch(/^\/verdict\/[^/]+$/);
  });

  test("sidebar nav links exist", async ({ page }) => {
    await page.goto("/");
    const sidebar = page.locator("nav.sidebar");
    await expect(sidebar.locator('a[href="/"]', { hasText: "Overview" })).toBeVisible();
    await expect(
      sidebar.locator('a[href="/api/v1/summary"]', { hasText: "JSON summary" }),
    ).toBeVisible();
  });
});
