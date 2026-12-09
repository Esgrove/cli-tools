"use strict";

(function () {
  var THEME_KEY = "visaparse-theme";
  var SVG_NS = "http://www.w3.org/2000/svg";
  var PAGE_SIZE = 100;
  var MONTH_SHORT = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
  var WEEKDAY_NAMES = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
  var SERIES_TOKENS = [
    "hsl(var(--accent))",
    "hsl(var(--teal))",
    "hsl(var(--highlight))",
    "hsl(var(--purple))",
    "hsl(var(--positive))",
    "hsl(var(--series-magenta))",
    "hsl(var(--series-amber))",
    "hsl(var(--series-lime))",
    "hsl(var(--series-coral))",
    "hsl(var(--muted-foreground))"
  ];

  var dataEl = document.getElementById("visaparse-data");
  var PAYLOAD = JSON.parse(dataEl ? dataEl.textContent : "{}");
  var ALL_ITEMS = Array.isArray(PAYLOAD.items) ? PAYLOAD.items : [];
  var ALL_YEARS = Array.from(new Set(ALL_ITEMS.map(function (it) { return it.year; }))).sort(function (a, b) { return a - b; });
  var ALL_CATEGORIES = Array.from(new Set(ALL_ITEMS.map(function (it) { return it.category; }))).sort();

  var state = {
    selectedYears: new Set(),
    category: "",
    search: "",
    djOnly: false,
    monthlyMode: "timeline",
    merchantMode: "spend",
    insightMode: "largest",
    sortField: "date",
    sortDir: "desc",
    page: 0,
    showAllRows: false
  };

  var tooltip = document.getElementById("floating-tooltip");

  function formatEuro(cents) {
    var negative = cents < 0;
    var abs = Math.abs(Math.round(cents));
    var euros = Math.floor(abs / 100);
    var rem = abs % 100;
    var whole = String(euros).replace(/\B(?=(\d{3})+(?!\d))/g, " ");
    var frac = rem < 10 ? "0" + rem : String(rem);
    return (negative ? "-" : "") + whole + "," + frac + "€";
  }

  function formatCompactEuro(cents) {
    var abs = Math.abs(cents) / 100;
    var sign = cents < 0 ? "-" : "";
    if (abs >= 1000) {
      return sign + (abs / 1000).toFixed(1) + "k€";
    }
    return sign + Math.round(abs) + "€";
  }

  function formatDelta(prev, curr) {
    if (prev === 0) return { text: "—", cls: "tone-muted" };
    var pct = ((curr - prev) / Math.abs(prev)) * 100;
    var text = (pct >= 0 ? "+" : "") + pct.toFixed(1) + "%";
    var cls = pct < -1 ? "tone-positive" : pct > 15 ? "tone-danger" : pct > 1 ? "tone-warning" : "tone-muted";
    return { text: text, cls: cls };
  }

  function categoryColor(name) {
    var idx = ALL_CATEGORIES.indexOf(name);
    if (idx < 0) idx = 0;
    return SERIES_TOKENS[idx % SERIES_TOKENS.length];
  }

  function yearColor(year) {
    var idx = ALL_YEARS.indexOf(year);
    if (idx < 0) idx = 0;
    return SERIES_TOKENS[idx % SERIES_TOKENS.length];
  }

  function el(tag, attrs, text) {
    var node = document.createElement(tag);
    if (attrs) {
      Object.keys(attrs).forEach(function (k) {
        if (k === "class") node.className = attrs[k];
        else if (k === "style") node.setAttribute("style", attrs[k]);
        else node.setAttribute(k, attrs[k]);
      });
    }
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function svgEl(tag, attrs, text) {
    var node = document.createElementNS(SVG_NS, tag);
    if (attrs) {
      Object.keys(attrs).forEach(function (k) {
        node.setAttribute(k, String(attrs[k]));
      });
    }
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function showTooltip(event, text) {
    tooltip.textContent = text;
    tooltip.classList.add("is-visible");
    moveTooltip(event);
  }

  function moveTooltip(event) {
    var pad = 12;
    var x = event.clientX + pad;
    var y = event.clientY + pad;
    var rect = tooltip.getBoundingClientRect();
    if (x + rect.width > window.innerWidth - 8) x = Math.max(8, event.clientX - rect.width - pad);
    if (y + rect.height > window.innerHeight - 8) y = Math.max(8, event.clientY - rect.height - pad);
    tooltip.style.left = x + "px";
    tooltip.style.top = y + "px";
  }

  function hideTooltip() {
    tooltip.classList.remove("is-visible");
  }

  function percentile(sorted, p) {
    if (!sorted.length) return null;
    if (sorted.length === 1) return sorted[0];
    var rank = (p / 100) * (sorted.length - 1);
    var lo = Math.floor(rank);
    var hi = Math.ceil(rank);
    return Math.round(sorted[lo] + (rank - lo) * (sorted[hi] - sorted[lo]));
  }

  function getFilteredItems() {
    var query = state.search.trim().toUpperCase();
    return ALL_ITEMS.filter(function (item) {
      if (state.selectedYears.size > 0 && !state.selectedYears.has(item.year)) return false;
      if (state.category && item.category !== state.category) return false;
      if (state.djOnly && !item.is_dj) return false;
      if (query) {
        var inName = item.name.toUpperCase().indexOf(query) !== -1;
        var inRaw = item.raw_name.toUpperCase().indexOf(query) !== -1;
        if (!inName && !inRaw) return false;
      }
      return true;
    });
  }

  function computeMetrics(items) {
    var gross = 0;
    var refunds = 0;
    var purchaseCount = 0;
    var refundCount = 0;
    var positive = [];
    var djNet = 0;
    var djCount = 0;
    var earliest = null;
    var latest = null;
    var monthlyMap = {};
    var yearlyMap = {};
    var categoryMap = {};
    var merchantMap = {};
    var weekdays = [0, 0, 0, 0, 0, 0, 0].map(function (_, idx) {
      return { idx: idx, name: WEEKDAY_NAMES[idx], net: 0, count: 0 };
    });

    items.forEach(function (item) {
      var cents = item.sum_cents;
      if (cents >= 0) {
        gross += cents;
        purchaseCount += 1;
        positive.push(cents);
      } else {
        refunds += cents;
        refundCount += 1;
      }
      if (item.is_dj) {
        djNet += cents;
        djCount += 1;
      }
      if (!earliest || item.date < earliest) earliest = item.date;
      if (!latest || item.date > latest) latest = item.date;

      var ym = item.year + "-" + (item.month < 10 ? "0" + item.month : String(item.month));
      if (!monthlyMap[ym]) monthlyMap[ym] = { label: ym, year: item.year, month: item.month, gross: 0, refunds: 0, net: 0, count: 0 };
      monthlyMap[ym].net += cents;
      monthlyMap[ym].count += 1;
      if (cents >= 0) monthlyMap[ym].gross += cents; else monthlyMap[ym].refunds += cents;

      if (!yearlyMap[item.year]) yearlyMap[item.year] = { year: item.year, gross: 0, refunds: 0, net: 0, count: 0, months: new Set() };
      yearlyMap[item.year].net += cents;
      yearlyMap[item.year].count += 1;
      yearlyMap[item.year].months.add(item.month);
      if (cents >= 0) yearlyMap[item.year].gross += cents; else yearlyMap[item.year].refunds += cents;

      if (!categoryMap[item.category]) categoryMap[item.category] = { name: item.category, net: 0, count: 0, merchants: new Set() };
      categoryMap[item.category].net += cents;
      categoryMap[item.category].count += 1;
      categoryMap[item.category].merchants.add(item.name);

      if (!merchantMap[item.name]) merchantMap[item.name] = { name: item.name, category: item.category, net: 0, count: 0 };
      merchantMap[item.name].net += cents;
      merchantMap[item.name].count += 1;

      if (item.weekday >= 0 && item.weekday < 7) {
        weekdays[item.weekday].net += cents;
        weekdays[item.weekday].count += 1;
      }
    });

    positive.sort(function (a, b) { return a - b; });
    var net = gross + refunds;
    var monthly = Object.keys(monthlyMap).sort().map(function (k) { return monthlyMap[k]; });
    monthly.forEach(function (entry, idx) {
      var start = Math.max(0, idx - 2);
      var sum = 0;
      for (var i = start; i <= idx; i += 1) sum += monthly[i].net;
      entry.rolling3m = Math.round(sum / (idx - start + 1));
    });

    var yearly = Object.keys(yearlyMap).map(Number).sort(function (a, b) { return a - b; }).map(function (y) {
      var row = yearlyMap[y];
      row.activeMonths = row.months.size;
      row.monthlyAvg = row.activeMonths > 0 ? Math.round(row.net / row.activeMonths) : 0;
      return row;
    });

    var categories = Object.keys(categoryMap).map(function (k) {
      var row = categoryMap[k];
      row.share = net !== 0 ? (row.net / net) * 100 : 0;
      return row;
    }).sort(function (a, b) { return b.net - a.net || a.name.localeCompare(b.name); });

    var merchantsBySpend = Object.keys(merchantMap).map(function (k) {
      var row = merchantMap[k];
      row.avg = row.count > 0 ? Math.round(row.net / row.count) : 0;
      row.share = net !== 0 ? (row.net / net) * 100 : 0;
      return row;
    }).sort(function (a, b) { return b.net - a.net || a.name.localeCompare(b.name); });

    var merchantsByFreq = merchantsBySpend.slice().sort(function (a, b) {
      return b.count - a.count || b.net - a.net || a.name.localeCompare(b.name);
    });

    var largest = items.filter(function (it) { return it.sum_cents > 0; })
      .sort(function (a, b) { return b.sum_cents - a.sum_cents || a.date.localeCompare(b.date); })
      .slice(0, 15);

    return {
      net: net,
      gross: gross,
      refunds: refunds,
      purchaseCount: purchaseCount,
      refundCount: refundCount,
      totalCount: items.length,
      uniqueMerchants: merchantsBySpend.length,
      activeMonths: monthly.length,
      monthlyAvg: monthly.length > 0 ? Math.round(net / monthly.length) : 0,
      median: percentile(positive, 50),
      p90: percentile(positive, 90),
      djNet: djNet,
      djCount: djCount,
      djShare: net !== 0 ? (djNet / net) * 100 : 0,
      earliest: earliest,
      latest: latest,
      monthly: monthly,
      yearly: yearly,
      categories: categories,
      merchantsBySpend: merchantsBySpend,
      merchantsByFreq: merchantsByFreq,
      weekdays: weekdays,
      largest: largest
    };
  }

  function renderThemeButton() {
    var btn = document.getElementById("btn-theme");
    if (!btn) return;
    var isDark = document.documentElement.classList.contains("dark");
    btn.textContent = isDark ? "Light Theme" : "Dark Theme";
    btn.setAttribute("aria-label", isDark ? "Switch to light theme" : "Switch to dark theme");
  }

  function renderFilterControls() {
    var yearWrap = document.getElementById("year-filters");
    yearWrap.innerHTML = "";
    yearWrap.appendChild(el("span", { class: "control-label" }, "Years"));

    var allBtn = el("button", {
      type: "button",
      class: "btn" + (state.selectedYears.size === 0 ? " is-active" : "")
    }, "All (" + ALL_YEARS.length + ")");
    allBtn.addEventListener("click", function () {
      state.selectedYears.clear();
      state.page = 0;
      renderAll();
    });
    yearWrap.appendChild(allBtn);

    ALL_YEARS.forEach(function (year) {
      var active = state.selectedYears.has(year);
      var btn = el("button", {
        type: "button",
        class: "btn" + (active ? " is-active" : "")
      }, String(year));
      btn.addEventListener("click", function () {
        if (state.selectedYears.has(year)) {
          state.selectedYears.delete(year);
        } else {
          state.selectedYears.add(year);
        }
        state.page = 0;
        renderAll();
      });
      yearWrap.appendChild(btn);
    });

    var select = document.getElementById("category-filter");
    if (select.options.length <= 1) {
      ALL_CATEGORIES.forEach(function (cat) {
        select.appendChild(el("option", { value: cat }, cat));
      });
    }
    select.value = state.category;

    var djBtn = document.getElementById("btn-dj-only");
    djBtn.classList.toggle("is-dj-active", state.djOnly);
  }

  function renderHeaderAndKpis(metrics) {
    document.getElementById("header-range-pill").textContent =
      metrics.earliest && metrics.latest ? metrics.earliest + " .. " + metrics.latest : "No data";
    document.getElementById("header-count-pill").textContent =
      metrics.totalCount + " items · " + metrics.activeMonths + " mo";

    var recon = PAYLOAD.reconciliation || { warnings: [], statement_count: 0, matched_statements: 0, mismatched_statements: 0 };
    var reconPill = document.getElementById("header-recon-pill");
    if (recon.warnings && recon.warnings.length > 0) {
      reconPill.classList.remove("hidden", "pill-positive");
      reconPill.classList.add(recon.mismatched_statements > 0 ? "pill-danger" : "pill-warning");
      reconPill.textContent = recon.warnings.length + " notice" + (recon.warnings.length === 1 ? "" : "s");
    } else if (recon.statement_count > 0) {
      reconPill.classList.remove("hidden", "pill-warning", "pill-danger");
      reconPill.classList.add("pill-positive");
      reconPill.textContent = recon.statement_count + " statements ok";
    } else {
      reconPill.classList.add("hidden");
    }

    var kpiGrid = document.getElementById("kpi-grid");
    kpiGrid.innerHTML = "";
    var tiles = [
      {
        label: "Net Spending",
        value: formatEuro(metrics.net),
        sub: metrics.totalCount + " transactions · " + metrics.uniqueMerchants + " merchants",
        cls: "tone-highlight"
      },
      {
        label: "Gross Purchases",
        value: formatEuro(metrics.gross),
        sub: metrics.purchaseCount + " charges",
        cls: ""
      },
      {
        label: "Refunds & Credits",
        value: formatEuro(metrics.refunds),
        sub: metrics.refundCount + " refund" + (metrics.refundCount === 1 ? "" : "s"),
        cls: "tone-positive"
      },
      {
        label: "Monthly Average",
        value: formatEuro(metrics.monthlyAvg),
        sub: "across " + metrics.activeMonths + " active month" + (metrics.activeMonths === 1 ? "" : "s"),
        cls: "tone-teal"
      },
      {
        label: "Median / P90 Ticket",
        value: metrics.median !== null ? formatEuro(metrics.median) : "—",
        sub: "P90 " + (metrics.p90 !== null ? formatEuro(metrics.p90) : "—"),
        cls: "tone-accent"
      },
      {
        label: "DJ Sheet Share",
        value: formatEuro(metrics.djNet),
        sub: metrics.djShare.toFixed(1) + "% · " + metrics.djCount + " items",
        cls: "tone-purple"
      }
    ];

    tiles.forEach(function (tile) {
      var box = el("div", { class: "kpi-tile" });
      box.appendChild(el("div", { class: "kpi-label" }, tile.label));
      box.appendChild(el("div", { class: "kpi-value " + tile.cls }, tile.value));
      box.appendChild(el("div", { class: "kpi-sub" }, tile.sub));
      kpiGrid.appendChild(box);
    });
  }

  function renderReconciliation() {
    var recon = PAYLOAD.reconciliation || { warnings: [] };
    var panel = document.getElementById("reconciliation-panel");
    var list = document.getElementById("reconciliation-list");
    var summary = document.getElementById("reconciliation-summary");
    if (!recon.warnings || recon.warnings.length === 0) {
      panel.classList.add("hidden");
      return;
    }
    panel.classList.remove("hidden");
    summary.textContent = recon.warnings.length + " reconciliation notice(s)";
    list.innerHTML = "";

    recon.warnings.forEach(function (w) {
      var row = el("div", { class: "alert-item" });
      if (w.kind === "total_mismatch") {
        row.appendChild(el("span", { class: "pill pill-danger" }, "MISMATCH"));
        row.appendChild(el("span", {}, w.source_path + ": declared " + formatEuro(w.declared_cents) +
          " vs parsed " + formatEuro(w.parsed_cents) + " (diff " + formatEuro(w.difference_cents) + ")"));
      } else if (w.kind === "duplicate_statement") {
        row.appendChild(el("span", { class: "pill pill-warning" }, "DUPLICATE"));
        row.appendChild(el("span", {}, w.source_path + " duplicates " + w.existing_path));
      } else if (w.kind === "missing_months") {
        row.appendChild(el("span", { class: "pill pill-warning" }, "GAP"));
        var labels = (w.missing || []).map(function (m) {
          return m.year + "-" + (m.month < 10 ? "0" + m.month : String(m.month));
        }).join(", ");
        row.appendChild(el("span", {}, "Missing statement month(s): " + labels));
      }
      list.appendChild(row);
    });
  }

  function renderYearlyTable(metrics) {
    var panel = document.getElementById("yearly-panel");
    var tbody = document.querySelector("#yearly-table tbody");
    var readout = document.getElementById("yearly-readout");
    if (metrics.yearly.length <= 1) {
      panel.classList.add("hidden");
      return;
    }
    panel.classList.remove("hidden");
    readout.textContent = metrics.yearly.length + " years covered";
    tbody.innerHTML = "";

    metrics.yearly.forEach(function (row, idx) {
      var tr = el("tr");
      tr.appendChild(el("td", { style: "font-weight:700" }, String(row.year)));
      tr.appendChild(el("td", { class: "num tone-highlight" }, formatEuro(row.net)));
      tr.appendChild(el("td", { class: "num" }, formatEuro(row.gross)));
      tr.appendChild(el("td", { class: "num tone-positive" }, formatEuro(row.refunds)));
      tr.appendChild(el("td", { class: "num" }, String(row.count)));
      tr.appendChild(el("td", { class: "num" }, String(row.activeMonths)));
      tr.appendChild(el("td", { class: "num" }, formatEuro(row.monthlyAvg)));
      var delta = idx > 0 ? formatDelta(metrics.yearly[idx - 1].net, row.net) : { text: "—", cls: "tone-muted" };
      tr.appendChild(el("td", { class: "num " + delta.cls }, delta.text));
      tbody.appendChild(tr);
    });
  }

  function bindChartHover(svg, readoutEl, defaultText) {
    var cols = Array.prototype.slice.call(svg.querySelectorAll("[data-chart-col]"));
    cols.forEach(function (col) {
      col.addEventListener("mouseenter", function (event) {
        cols.forEach(function (other) { other.classList.toggle("is-active", other === col); });
        var info = col.getAttribute("data-chart-readout") || defaultText;
        readoutEl.textContent = info;
        showTooltip(event, col.getAttribute("data-tooltip") || info);
      });
      col.addEventListener("mousemove", moveTooltip);
      col.addEventListener("mouseleave", function () {
        col.classList.remove("is-active");
        readoutEl.textContent = defaultText;
        hideTooltip();
      });
    });
  }

  function renderMonthlyChart(metrics) {
    var container = document.getElementById("monthly-chart");
    var legend = document.getElementById("monthly-legend");
    var readout = document.getElementById("monthly-readout");
    var btnTimeline = document.getElementById("btn-monthly-timeline");
    var btnYoy = document.getElementById("btn-monthly-yoy");
    var multiYear = metrics.yearly.length > 1;
    btnTimeline.classList.toggle("hidden", !multiYear);
    btnYoy.classList.toggle("hidden", !multiYear);
    if (!multiYear) state.monthlyMode = "timeline";
    btnTimeline.classList.toggle("is-active", state.monthlyMode === "timeline");
    btnYoy.classList.toggle("is-active", state.monthlyMode === "yoy");

    container.innerHTML = "";
    legend.innerHTML = "";

    if (!metrics.monthly.length) {
      container.appendChild(el("div", { class: "empty-state" }, "No monthly data for the current filters."));
      return;
    }

    var width = 640;
    var height = 240;
    var padL = 56;
    var padR = 16;
    var padT = 16;
    var padB = 34;
    var plotW = width - padL - padR;
    var plotH = height - padT - padB;
    var svg = svgEl("svg", { viewBox: "0 0 " + width + " " + height, class: "chart-svg" });

    if (state.monthlyMode === "yoy" && multiYear) {
      var years = metrics.yearly.map(function (y) { return y.year; });
      var grid = {};
      var maxVal = 100;
      metrics.monthly.forEach(function (m) {
        grid[m.year + "-" + m.month] = m;
        if (m.net > maxVal) maxVal = m.net;
      });
      for (var t = 0; t <= 4; t += 1) {
        var val = (maxVal / 4) * t;
        var yPos = padT + plotH - (val / maxVal) * plotH;
        svg.appendChild(svgEl("line", { x1: padL, y1: yPos, x2: width - padR, y2: yPos, class: "chart-grid-line" }));
        svg.appendChild(svgEl("text", { x: padL - 6, y: yPos + 3, "text-anchor": "end", class: "chart-axis-label" }, formatCompactEuro(val)));
      }
      var groupW = plotW / 12;
      var innerW = Math.max(4, (groupW - 8) / years.length);
      for (var monthIdx = 1; monthIdx <= 12; monthIdx += 1) {
        var gx = padL + (monthIdx - 1) * groupW;
        var groupNode = svgEl("g", { "data-chart-col": "1" });
        var lines = [MONTH_SHORT[monthIdx - 1]];
        years.forEach(function (yr, yi) {
          var rec = grid[yr + "-" + monthIdx];
          var net = rec ? Math.max(0, rec.net) : 0;
          var bh = (net / maxVal) * plotH;
          var bx = gx + 4 + yi * innerW;
          groupNode.appendChild(svgEl("rect", {
            x: bx,
            y: padT + plotH - bh,
            width: Math.max(2, innerW - 1.5),
            height: Math.max(0, bh),
            rx: 2,
            fill: yearColor(yr),
            class: "chart-bar"
          }));
          if (rec) lines.push(yr + ": " + formatEuro(rec.net) + " (" + rec.count + "x)");
        });
        groupNode.appendChild(svgEl("rect", { x: gx, y: padT, width: groupW, height: plotH, class: "chart-hit" }));
        groupNode.setAttribute("data-chart-readout", lines.join(" · "));
        groupNode.setAttribute("data-tooltip", lines.join("\n"));
        svg.appendChild(groupNode);
        svg.appendChild(svgEl("text", {
          x: gx + groupW / 2,
          y: height - 12,
          "text-anchor": "middle",
          class: "chart-axis-label"
        }, MONTH_SHORT[monthIdx - 1]));
      }
      years.forEach(function (yr) {
        var item = el("span", { class: "legend-item" });
        item.appendChild(el("span", { class: "legend-swatch", style: "background:" + yearColor(yr) }));
        item.appendChild(el("span", {}, String(yr)));
        legend.appendChild(item);
      });
      container.appendChild(svg);
      bindChartHover(svg, readout, "Grouped Jan–Dec year-over-year spend");
      return;
    }

    var maxNet = metrics.monthly.reduce(function (acc, m) { return Math.max(acc, m.net, m.rolling3m); }, 100);
    for (var step = 0; step <= 4; step += 1) {
      var tickVal = (maxNet / 4) * step;
      var ty = padT + plotH - (tickVal / maxNet) * plotH;
      svg.appendChild(svgEl("line", { x1: padL, y1: ty, x2: width - padR, y2: ty, class: "chart-grid-line" }));
      svg.appendChild(svgEl("text", { x: padL - 6, y: ty + 3, "text-anchor": "end", class: "chart-axis-label" }, formatCompactEuro(tickVal)));
    }

    var colW = plotW / metrics.monthly.length;
    var barW = Math.max(4, Math.min(34, colW * 0.68));
    var labelEvery = Math.max(1, Math.ceil(metrics.monthly.length / 10));
    var linePoints = [];

    metrics.monthly.forEach(function (m, idx) {
      var cx = padL + idx * colW + colW / 2;
      var bh = (Math.max(0, m.net) / maxNet) * plotH;
      var by = padT + plotH - bh;
      var ry = padT + plotH - (Math.max(0, m.rolling3m) / maxNet) * plotH;
      linePoints.push(cx.toFixed(1) + "," + ry.toFixed(1));

      var col = svgEl("g", {
        "data-chart-col": "1",
        "data-chart-readout": m.label + " · " + formatEuro(m.net) + " (" + m.count + "x) · 3m avg " + formatEuro(m.rolling3m),
        "data-tooltip": m.label + "\nNet: " + formatEuro(m.net) + "\nPurchases: " + formatEuro(m.gross) + "\nRefunds: " + formatEuro(m.refunds) + "\n3m avg: " + formatEuro(m.rolling3m) + " (" + m.count + " items)"
      });
      col.appendChild(svgEl("rect", {
        x: cx - barW / 2,
        y: by,
        width: barW,
        height: Math.max(0, bh),
        rx: 2,
        fill: "hsl(var(--teal))",
        class: "chart-bar"
      }));
      col.appendChild(svgEl("rect", { x: padL + idx * colW, y: padT, width: colW, height: plotH, class: "chart-hit" }));
      svg.appendChild(col);

      if (idx % labelEvery === 0 || idx === metrics.monthly.length - 1) {
        svg.appendChild(svgEl("text", {
          x: cx,
          y: height - 12,
          "text-anchor": "middle",
          class: "chart-axis-label"
        }, m.label));
      }
    });

    if (linePoints.length > 1) {
      svg.appendChild(svgEl("polyline", {
        points: linePoints.join(" "),
        fill: "none",
        stroke: "hsl(var(--highlight))",
        "stroke-width": 2,
        "pointer-events": "none"
      }));
    }

    var barLegend = el("span", { class: "legend-item" });
    barLegend.appendChild(el("span", { class: "legend-swatch", style: "background:hsl(var(--teal))" }));
    barLegend.appendChild(el("span", {}, "Monthly Net"));
    legend.appendChild(barLegend);

    var avgLegend = el("span", { class: "legend-item" });
    avgLegend.appendChild(el("span", { class: "legend-swatch", style: "background:hsl(var(--highlight))" }));
    avgLegend.appendChild(el("span", {}, "3-Month Rolling Avg"));
    legend.appendChild(avgLegend);

    container.appendChild(svg);
    bindChartHover(svg, readout, "Hover a bar for monthly breakdown");
  }

  function renderCumulativeChart(metrics) {
    var container = document.getElementById("cumulative-chart");
    var legend = document.getElementById("cumulative-legend");
    var readout = document.getElementById("cumulative-readout");
    container.innerHTML = "";
    legend.innerHTML = "";

    if (!metrics.monthly.length) {
      container.appendChild(el("div", { class: "empty-state" }, "No data for cumulative curve."));
      return;
    }

    var width = 640;
    var height = 240;
    var padL = 56;
    var padR = 16;
    var padT = 16;
    var padB = 34;
    var plotW = width - padL - padR;
    var plotH = height - padT - padB;
    var svg = svgEl("svg", { viewBox: "0 0 " + width + " " + height, class: "chart-svg" });

    var years = metrics.yearly.map(function (y) { return y.year; });
    if (years.length > 1) {
      var perYear = {};
      var maxCum = 100;
      years.forEach(function (yr) {
        var running = 0;
        perYear[yr] = [];
        for (var m = 1; m <= 12; m += 1) {
          var match = metrics.monthly.find(function (row) { return row.year === yr && row.month === m; });
          if (match) running += match.net;
          perYear[yr].push({ month: m, cum: running, hasData: Boolean(match) });
          if (running > maxCum) maxCum = running;
        }
      });

      for (var t = 0; t <= 4; t += 1) {
        var val = (maxCum / 4) * t;
        var yPos = padT + plotH - (val / maxCum) * plotH;
        svg.appendChild(svgEl("line", { x1: padL, y1: yPos, x2: width - padR, y2: yPos, class: "chart-grid-line" }));
        svg.appendChild(svgEl("text", { x: padL - 6, y: yPos + 3, "text-anchor": "end", class: "chart-axis-label" }, formatCompactEuro(val)));
      }

      years.forEach(function (yr) {
        var pts = perYear[yr].map(function (pt, idx) {
          var x = padL + (idx / 11) * plotW;
          var y = padT + plotH - (Math.max(0, pt.cum) / maxCum) * plotH;
          return x.toFixed(1) + "," + y.toFixed(1);
        });
        svg.appendChild(svgEl("polyline", {
          points: pts.join(" "),
          fill: "none",
          stroke: yearColor(yr),
          "stroke-width": 2.2
        }));
        var item = el("span", { class: "legend-item" });
        item.appendChild(el("span", { class: "legend-swatch", style: "background:" + yearColor(yr) }));
        item.appendChild(el("span", {}, String(yr)));
        legend.appendChild(item);
      });

      for (var mIdx = 0; mIdx < 12; mIdx += 1) {
        var cx = padL + (mIdx / 11) * plotW;
        var summary = [MONTH_SHORT[mIdx]].concat(years.map(function (yr) {
          return yr + ": " + formatEuro(perYear[yr][mIdx].cum);
        }));
        var col = svgEl("g", {
          "data-chart-col": "1",
          "data-chart-readout": summary.join(" · "),
          "data-tooltip": summary.join("\n")
        });
        col.appendChild(svgEl("rect", { x: cx - plotW / 24, y: padT, width: plotW / 12, height: plotH, class: "chart-hit" }));
        svg.appendChild(col);
        svg.appendChild(svgEl("text", { x: cx, y: height - 12, "text-anchor": "middle", class: "chart-axis-label" }, MONTH_SHORT[mIdx]));
      }
      container.appendChild(svg);
      bindChartHover(svg, readout, "Year-to-date cumulative trajectories");
      return;
    }

    var runningTotal = 0;
    var points = metrics.monthly.map(function (m) {
      runningTotal += m.net;
      return { label: m.label, cum: runningTotal, net: m.net };
    });
    var maxVal = Math.max(100, points[points.length - 1].cum);
    for (var s = 0; s <= 4; s += 1) {
      var v = (maxVal / 4) * s;
      var gy = padT + plotH - (v / maxVal) * plotH;
      svg.appendChild(svgEl("line", { x1: padL, y1: gy, x2: width - padR, y2: gy, class: "chart-grid-line" }));
      svg.appendChild(svgEl("text", { x: padL - 6, y: gy + 3, "text-anchor": "end", class: "chart-axis-label" }, formatCompactEuro(v)));
    }

    var coords = points.map(function (pt, idx) {
      var x = points.length === 1 ? padL + plotW / 2 : padL + (idx / (points.length - 1)) * plotW;
      var y = padT + plotH - (Math.max(0, pt.cum) / maxVal) * plotH;
      return { x: x, y: y, pt: pt };
    });

    if (coords.length > 1) {
      var area = "M " + coords[0].x + " " + (padT + plotH) + " " +
        coords.map(function (c) { return "L " + c.x.toFixed(1) + " " + c.y.toFixed(1); }).join(" ") +
        " L " + coords[coords.length - 1].x + " " + (padT + plotH) + " Z";
      svg.appendChild(svgEl("path", { d: area, fill: "hsl(var(--accent) / 0.12)" }));
      svg.appendChild(svgEl("polyline", {
        points: coords.map(function (c) { return c.x.toFixed(1) + "," + c.y.toFixed(1); }).join(" "),
        fill: "none",
        stroke: "hsl(var(--accent))",
        "stroke-width": 2.2
      }));
    }

    var labelEvery = Math.max(1, Math.ceil(coords.length / 8));
    coords.forEach(function (c, idx) {
      var col = svgEl("g", {
        "data-chart-col": "1",
        "data-chart-readout": c.pt.label + " · Cumulative " + formatEuro(c.pt.cum) + " (+" + formatEuro(c.pt.net) + ")",
        "data-tooltip": c.pt.label + "\nCumulative: " + formatEuro(c.pt.cum) + "\nMonth net: " + formatEuro(c.pt.net)
      });
      col.appendChild(svgEl("circle", { cx: c.x, cy: c.y, r: 3.5, fill: "hsl(var(--accent))", class: "chart-bar" }));
      col.appendChild(svgEl("circle", { cx: c.x, cy: c.y, r: 12, class: "chart-hit" }));
      svg.appendChild(col);
      if (idx % labelEvery === 0 || idx === coords.length - 1) {
        svg.appendChild(svgEl("text", { x: c.x, y: height - 12, "text-anchor": "middle", class: "chart-axis-label" }, c.pt.label));
      }
    });

    container.appendChild(svg);
    bindChartHover(svg, readout, "Cumulative net spend: " + formatEuro(runningTotal));
  }

  function renderCategorySection(metrics) {
    var donutWrap = document.getElementById("category-donut");
    var listWrap = document.getElementById("category-list");
    var readout = document.getElementById("category-readout");
    donutWrap.innerHTML = "";
    listWrap.innerHTML = "";

    var positives = metrics.categories.filter(function (c) { return c.net > 0; });
    if (!positives.length) {
      donutWrap.appendChild(el("div", { class: "empty-state" }, "No category data"));
      return;
    }

    var totalPos = positives.reduce(function (s, c) { return s + c.net; }, 0);
    var size = 196;
    var r = 68;
    var cx = size / 2;
    var cy = size / 2;
    var circ = 2 * Math.PI * r;
    var offset = 0;
    var svg = svgEl("svg", { viewBox: "0 0 " + size + " " + size, class: "chart-svg", style: "max-width:196px;margin:0 auto" });

    positives.forEach(function (cat) {
      var frac = cat.net / totalPos;
      var dash = frac * circ;
      var seg = svgEl("g", {
        "data-chart-col": "1",
        "data-chart-readout": cat.name + " · " + formatEuro(cat.net) + " (" + cat.share.toFixed(1) + "%)",
        "data-tooltip": cat.name + "\n" + formatEuro(cat.net) + " (" + cat.share.toFixed(1) + "%)\n" + cat.count + " items"
      });
      var circle = svgEl("circle", {
        cx: cx,
        cy: cy,
        r: r,
        fill: "none",
        stroke: categoryColor(cat.name),
        "stroke-width": 24,
        "stroke-dasharray": dash.toFixed(2) + " " + (circ - dash).toFixed(2),
        "stroke-dashoffset": (-offset).toFixed(2),
        transform: "rotate(-90 " + cx + " " + cy + ")",
        class: "chart-bar"
      });
      seg.appendChild(circle);
      seg.addEventListener("click", function () {
        state.category = state.category === cat.name ? "" : cat.name;
        state.page = 0;
        renderAll();
      });
      svg.appendChild(seg);
      offset += dash;
    });

    svg.appendChild(svgEl("text", { x: cx, y: cy - 3, "text-anchor": "middle", class: "chart-axis-label" }, "TOTAL"));
    svg.appendChild(svgEl("text", {
      x: cx,
      y: cy + 14,
      "text-anchor": "middle",
      fill: "hsl(var(--foreground))",
      style: "font-family:var(--font-display);font-size:13px;font-weight:700"
    }, formatCompactEuro(metrics.net)));

    donutWrap.appendChild(svg);
    bindChartHover(svg, readout, state.category ? "Filtered: " + state.category : "Click a category to filter");

    metrics.categories.forEach(function (cat) {
      var row = el("div", { class: "cat-row" + (state.category === cat.name ? " is-selected" : "") });
      row.appendChild(el("span", { class: "legend-swatch", style: "background:" + categoryColor(cat.name) }));
      row.appendChild(el("span", { class: "cat-name" }, cat.name));
      row.appendChild(el("span", { class: "tone-muted" }, cat.share.toFixed(1) + "%"));
      row.appendChild(el("span", {}, formatEuro(cat.net)));
      row.addEventListener("click", function () {
        state.category = state.category === cat.name ? "" : cat.name;
        state.page = 0;
        renderAll();
      });
      listWrap.appendChild(row);
    });
  }

  function renderWeekdayChart(metrics) {
    var container = document.getElementById("weekday-chart");
    var readout = document.getElementById("weekday-readout");
    container.innerHTML = "";

    var weekdaySum = metrics.weekdays.slice(0, 5).reduce(function (s, d) { return s + d.net; }, 0);
    var weekendSum = metrics.weekdays.slice(5).reduce(function (s, d) { return s + d.net; }, 0);
    var wkShare = metrics.net !== 0 ? (weekdaySum / metrics.net) * 100 : 0;
    var weShare = metrics.net !== 0 ? (weekendSum / metrics.net) * 100 : 0;
    var defaultReadout = "Weekday " + wkShare.toFixed(1) + "% · Weekend " + weShare.toFixed(1) + "%";
    readout.textContent = defaultReadout;

    var maxDay = metrics.weekdays.reduce(function (acc, d) { return Math.max(acc, d.net); }, 100);
    var width = 520;
    var height = 210;
    var padL = 52;
    var padR = 14;
    var padT = 16;
    var padB = 30;
    var plotW = width - padL - padR;
    var plotH = height - padT - padB;
    var svg = svgEl("svg", { viewBox: "0 0 " + width + " " + height, class: "chart-svg" });

    for (var s = 0; s <= 4; s += 1) {
      var val = (maxDay / 4) * s;
      var y = padT + plotH - (val / maxDay) * plotH;
      svg.appendChild(svgEl("line", { x1: padL, y1: y, x2: width - padR, y2: y, class: "chart-grid-line" }));
      svg.appendChild(svgEl("text", { x: padL - 6, y: y + 3, "text-anchor": "end", class: "chart-axis-label" }, formatCompactEuro(val)));
    }

    var colW = plotW / 7;
    var barW = colW * 0.56;
    metrics.weekdays.forEach(function (day, idx) {
      var cx = padL + idx * colW + colW / 2;
      var bh = (Math.max(0, day.net) / maxDay) * plotH;
      var share = metrics.net !== 0 ? (day.net / metrics.net) * 100 : 0;
      var isWeekend = idx >= 5;
      var col = svgEl("g", {
        "data-chart-col": "1",
        "data-chart-readout": day.name + " · " + formatEuro(day.net) + " (" + share.toFixed(1) + "%, " + day.count + "x)",
        "data-tooltip": day.name + "\n" + formatEuro(day.net) + " (" + share.toFixed(1) + "%)\n" + day.count + " transactions"
      });
      col.appendChild(svgEl("rect", {
        x: cx - barW / 2,
        y: padT + plotH - bh,
        width: barW,
        height: Math.max(0, bh),
        rx: 2,
        fill: isWeekend ? "hsl(var(--purple))" : "hsl(var(--accent))",
        class: "chart-bar"
      }));
      col.appendChild(svgEl("rect", { x: padL + idx * colW, y: padT, width: colW, height: plotH, class: "chart-hit" }));
      svg.appendChild(col);
      svg.appendChild(svgEl("text", { x: cx, y: height - 10, "text-anchor": "middle", class: "chart-axis-label" }, day.name));
    });

    container.appendChild(svg);
    bindChartHover(svg, readout, defaultReadout);
  }

  function renderTopMerchantsChart(metrics) {
    var container = document.getElementById("merchant-chart");
    var readout = document.getElementById("merchant-readout");
    document.getElementById("btn-merchants-spend").classList.toggle("is-active", state.merchantMode === "spend");
    document.getElementById("btn-merchants-freq").classList.toggle("is-active", state.merchantMode === "freq");
    container.innerHTML = "";

    var list = (state.merchantMode === "freq" ? metrics.merchantsByFreq : metrics.merchantsBySpend).slice(0, 15);
    if (!list.length) {
      container.appendChild(el("div", { class: "empty-state" }, "No merchants match the current filter."));
      return;
    }

    var rowH = 24;
    var width = 960;
    var height = list.length * rowH + 12;
    var labelW = 240;
    var valueW = 135;
    var barArea = width - labelW - valueW - 16;
    var maxMetric = list.reduce(function (acc, m) {
      return Math.max(acc, state.merchantMode === "freq" ? m.count : m.net);
    }, 1);

    var svg = svgEl("svg", { viewBox: "0 0 " + width + " " + height, class: "chart-svg" });
    list.forEach(function (m, idx) {
      var y = idx * rowH + 6;
      var metricVal = state.merchantMode === "freq" ? m.count : Math.max(0, m.net);
      var bw = Math.max(2, (metricVal / maxMetric) * barArea);
      var label = m.name.length > 30 ? m.name.slice(0, 29) + "…" : m.name;

      var row = svgEl("g", {
        "data-chart-col": "1",
        "data-chart-readout": m.name + " · " + formatEuro(m.net) + " (" + m.count + "x, avg " + formatEuro(m.avg) + ")",
        "data-tooltip": m.name + " [" + m.category + "]\nTotal: " + formatEuro(m.net) + " (" + m.share.toFixed(1) + "%)\nCount: " + m.count + " · Avg: " + formatEuro(m.avg)
      });
      row.addEventListener("click", function () {
        state.search = state.search === m.name ? "" : m.name;
        document.getElementById("merchant-search").value = state.search;
        state.page = 0;
        renderAll();
      });
      row.appendChild(svgEl("rect", { x: 0, y: y - 2, width: width, height: rowH, class: "chart-hit" }));
      row.appendChild(svgEl("text", { x: 4, y: y + 13, class: "chart-axis-label", fill: "hsl(var(--foreground))" }, label));
      row.appendChild(svgEl("rect", {
        x: labelW,
        y: y + 3,
        width: bw,
        height: 13,
        rx: 2,
        fill: categoryColor(m.category),
        class: "chart-bar"
      }));
      var rightText = state.merchantMode === "freq"
        ? m.count + "x · " + formatEuro(m.net)
        : formatEuro(m.net) + " (" + m.share.toFixed(1) + "%)";
      row.appendChild(svgEl("text", {
        x: width - 4,
        y: y + 13,
        "text-anchor": "end",
        class: "chart-axis-label"
      }, rightText));
      svg.appendChild(row);
    });

    container.appendChild(svg);
    bindChartHover(svg, readout, "Click any merchant bar to filter transactions");
  }

  function renderInsights(metrics) {
    var recBody = document.querySelector("#recurring-table tbody");
    var recReadout = document.getElementById("recurring-readout");
    var recurring = Array.isArray(PAYLOAD.recurring) ? PAYLOAD.recurring : [];
    recBody.innerHTML = "";
    if (!recurring.length) {
      recReadout.textContent = "none detected";
      var tr = el("tr");
      tr.appendChild(el("td", { colspan: "6", class: "empty-state" }, "No recurring subscriptions detected (requires 3+ months)."));
      recBody.appendChild(tr);
    } else {
      var annualSum = recurring.reduce(function (s, r) { return s + r.estimated_annual_cents; }, 0);
      recReadout.textContent = recurring.length + " detected · est. " + formatEuro(annualSum) + "/yr";
      recurring.slice(0, 15).forEach(function (r) {
        var tr = el("tr");
        var nameTd = el("td");
        var link = el("span", { class: "merchant-link" }, r.name);
        link.addEventListener("click", function () {
          state.search = r.name;
          document.getElementById("merchant-search").value = state.search;
          state.page = 0;
          renderAll();
        });
        nameTd.appendChild(link);
        tr.appendChild(nameTd);
        tr.appendChild(el("td", {}, r.category));
        tr.appendChild(el("td", { class: "num" }, String(r.distinct_months)));
        tr.appendChild(el("td", { class: "num" }, formatEuro(r.typical_amount_cents)));
        tr.appendChild(el("td", { class: "num tone-teal" }, formatEuro(r.estimated_monthly_cents)));
        tr.appendChild(el("td", { class: "num tone-highlight" }, formatEuro(r.estimated_annual_cents)));
        recBody.appendChild(tr);
      });
    }

    var movers = Array.isArray(PAYLOAD.yoy_movers) ? PAYLOAD.yoy_movers : [];
    var btnLargest = document.getElementById("btn-insight-largest");
    var btnMovers = document.getElementById("btn-insight-movers");
    btnMovers.classList.toggle("hidden", !movers.length);
    if (!movers.length) state.insightMode = "largest";
    btnLargest.classList.toggle("is-active", state.insightMode === "largest");
    btnMovers.classList.toggle("is-active", state.insightMode === "movers");

    var head = document.querySelector("#insight-table thead");
    var body = document.querySelector("#insight-table tbody");
    var title = document.getElementById("right-insight-title");
    var readout = document.getElementById("insight-readout");
    head.innerHTML = "";
    body.innerHTML = "";

    if (state.insightMode === "movers" && movers.length) {
      title.textContent = "YoY Merchant Movers";
      readout.textContent = movers[0].current_year + " vs " + movers[0].previous_year;
      var htr = el("tr");
      ["Merchant", String(movers[0].previous_year), String(movers[0].current_year), "Change"].forEach(function (h, i) {
        htr.appendChild(el("th", { class: i > 0 ? "num" : "" }, h));
      });
      head.appendChild(htr);
      movers.slice(0, 15).forEach(function (m) {
        var tr = el("tr");
        tr.appendChild(el("td", {}, m.name));
        tr.appendChild(el("td", { class: "num tone-muted" }, formatEuro(m.previous_cents)));
        tr.appendChild(el("td", { class: "num" }, formatEuro(m.current_cents)));
        var cls = m.delta_cents > 0 ? "tone-danger" : "tone-positive";
        var prefix = m.delta_cents > 0 ? "+" : "";
        tr.appendChild(el("td", { class: "num " + cls }, prefix + formatEuro(m.delta_cents)));
        body.appendChild(tr);
      });
    } else {
      title.textContent = "Largest Purchases";
      readout.textContent = "top " + metrics.largest.length;
      var ltr = el("tr");
      ["Date", "Merchant", "Category", "Amount"].forEach(function (h, i) {
        ltr.appendChild(el("th", { class: i === 3 ? "num" : "" }, h));
      });
      head.appendChild(ltr);
      if (!metrics.largest.length) {
        var emptyTr = el("tr");
        emptyTr.appendChild(el("td", { colspan: "4", class: "empty-state" }, "No positive purchases match the filter."));
        body.appendChild(emptyTr);
      } else {
        metrics.largest.forEach(function (it) {
          var tr = el("tr");
          tr.appendChild(el("td", { class: "tone-muted" }, it.date));
          tr.appendChild(el("td", {}, it.name));
          tr.appendChild(el("td", {}, it.category));
          tr.appendChild(el("td", { class: "num tone-highlight" }, formatEuro(it.sum_cents)));
          body.appendChild(tr);
        });
      }
    }
  }

  function renderTransactionsTable(filtered) {
    var sorted = filtered.slice().sort(function (a, b) {
      var cmp = 0;
      if (state.sortField === "sum_cents") cmp = a.sum_cents - b.sum_cents;
      else if (state.sortField === "name") cmp = a.name.localeCompare(b.name);
      else if (state.sortField === "category") cmp = a.category.localeCompare(b.category);
      else cmp = a.date.localeCompare(b.date);
      return state.sortDir === "asc" ? cmp : -cmp;
    });

    var totalPages = Math.max(1, Math.ceil(sorted.length / PAGE_SIZE));
    if (state.page >= totalPages) state.page = totalPages - 1;
    var slice = state.showAllRows
      ? sorted
      : sorted.slice(state.page * PAGE_SIZE, (state.page + 1) * PAGE_SIZE);

    var tbody = document.querySelector("#transactions-table tbody");
    tbody.innerHTML = "";
    if (!slice.length) {
      var tr = el("tr");
      tr.appendChild(el("td", { colspan: "4", class: "empty-state" }, "No transactions match the active filters."));
      tbody.appendChild(tr);
    } else {
      slice.forEach(function (item) {
        var tr = el("tr");
        tr.appendChild(el("td", { class: "tone-muted" }, item.date));
        var nameCell = el("td");
        var link = el("span", { class: "merchant-link", title: item.raw_name }, item.name);
        link.addEventListener("click", function () {
          state.search = item.name;
          document.getElementById("merchant-search").value = state.search;
          state.page = 0;
          renderAll();
        });
        nameCell.appendChild(link);
        tr.appendChild(nameCell);

        var catCell = el("td");
        var badge = el("span", { class: "cat-badge" });
        badge.appendChild(el("span", { class: "legend-swatch", style: "background:" + categoryColor(item.category) }));
        badge.appendChild(el("span", {}, item.category));
        catCell.appendChild(badge);
        tr.appendChild(catCell);

        var amtCls = item.sum_cents < 0 ? "num tone-positive" : "num";
        tr.appendChild(el("td", { class: amtCls }, formatEuro(item.sum_cents)));
        tbody.appendChild(tr);
      });
    }

    document.getElementById("transactions-readout").textContent =
      sorted.length + " matching transaction" + (sorted.length === 1 ? "" : "s");
    document.getElementById("transactions-page-info").textContent = state.showAllRows
      ? "Showing all " + sorted.length + " rows"
      : "Page " + (state.page + 1) + " of " + totalPages + " (" + sorted.length + " rows)";
    document.getElementById("btn-prev-page").disabled = state.showAllRows || state.page === 0;
    document.getElementById("btn-next-page").disabled = state.showAllRows || state.page >= totalPages - 1;
    document.getElementById("btn-toggle-all").textContent = state.showAllRows ? "Paginate" : "Show All";

    Array.prototype.slice.call(document.querySelectorAll("#transactions-table th[data-sort]")).forEach(function (th) {
      var field = th.getAttribute("data-sort");
      var base = field === "date" ? "Date" : field === "name" ? "Merchant" : field === "category" ? "Category" : "Amount";
      th.textContent = field === state.sortField ? base + (state.sortDir === "asc" ? " ↑" : " ↓") : base;
    });
  }

  function exportFilteredCsv() {
    var rows = getFilteredItems();
    var lines = ["Date,Name,Category,Sum"];
    rows.forEach(function (item) {
      var esc = function (v) {
        var s = String(v);
        return /[",\n\r]/.test(s) ? "\"" + s.replace(/"/g, "\"\"") + "\"" : s;
      };
      var euros = (item.sum_cents / 100).toFixed(2);
      lines.push([item.date, esc(item.name), esc(item.category), euros].join(","));
    });
    var blob = new Blob([lines.join("\n") + "\n"], { type: "text/csv;charset=utf-8" });
    var url = URL.createObjectURL(blob);
    var anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = "visaparse-filtered.csv";
    document.body.appendChild(anchor);
    anchor.click();
    document.body.removeChild(anchor);
    URL.revokeObjectURL(url);
  }

  function renderAll() {
    var filtered = getFilteredItems();
    var metrics = computeMetrics(filtered);
    renderFilterControls();
    renderHeaderAndKpis(metrics);
    renderReconciliation();
    renderYearlyTable(metrics);
    renderMonthlyChart(metrics);
    renderCumulativeChart(metrics);
    renderCategorySection(metrics);
    renderWeekdayChart(metrics);
    renderTopMerchantsChart(metrics);
    renderInsights(metrics);
    renderTransactionsTable(filtered);
  }

  document.getElementById("btn-theme").addEventListener("click", function () {
    var nextDark = !document.documentElement.classList.contains("dark");
    document.documentElement.classList.toggle("dark", nextDark);
    try { localStorage.setItem(THEME_KEY, nextDark ? "dark" : "light"); } catch (e) {}
    renderThemeButton();
  });

  document.getElementById("btn-print").addEventListener("click", function () { window.print(); });
  document.getElementById("btn-export-csv").addEventListener("click", exportFilteredCsv);

  document.getElementById("category-filter").addEventListener("change", function (event) {
    state.category = event.target.value;
    state.page = 0;
    renderAll();
  });

  document.getElementById("merchant-search").addEventListener("input", function (event) {
    state.search = event.target.value;
    state.page = 0;
    renderAll();
  });

  document.getElementById("btn-dj-only").addEventListener("click", function () {
    state.djOnly = !state.djOnly;
    state.page = 0;
    renderAll();
  });

  document.getElementById("btn-reset-filters").addEventListener("click", function () {
    state.selectedYears.clear();
    state.category = "";
    state.search = "";
    state.djOnly = false;
    state.page = 0;
    document.getElementById("merchant-search").value = "";
    renderAll();
  });

  document.getElementById("btn-monthly-timeline").addEventListener("click", function () {
    state.monthlyMode = "timeline";
    renderAll();
  });
  document.getElementById("btn-monthly-yoy").addEventListener("click", function () {
    state.monthlyMode = "yoy";
    renderAll();
  });
  document.getElementById("btn-merchants-spend").addEventListener("click", function () {
    state.merchantMode = "spend";
    renderAll();
  });
  document.getElementById("btn-merchants-freq").addEventListener("click", function () {
    state.merchantMode = "freq";
    renderAll();
  });
  document.getElementById("btn-insight-largest").addEventListener("click", function () {
    state.insightMode = "largest";
    renderAll();
  });
  document.getElementById("btn-insight-movers").addEventListener("click", function () {
    state.insightMode = "movers";
    renderAll();
  });

  document.getElementById("btn-prev-page").addEventListener("click", function () {
    if (state.page > 0) { state.page -= 1; renderTransactionsTable(getFilteredItems()); }
  });
  document.getElementById("btn-next-page").addEventListener("click", function () {
    state.page += 1;
    renderTransactionsTable(getFilteredItems());
  });
  document.getElementById("btn-toggle-all").addEventListener("click", function () {
    state.showAllRows = !state.showAllRows;
    renderTransactionsTable(getFilteredItems());
  });

  Array.prototype.slice.call(document.querySelectorAll("#transactions-table th[data-sort]")).forEach(function (th) {
    th.addEventListener("click", function () {
      var field = th.getAttribute("data-sort");
      if (state.sortField === field) {
        state.sortDir = state.sortDir === "asc" ? "desc" : "asc";
      } else {
        state.sortField = field;
        state.sortDir = field === "name" || field === "category" ? "asc" : "desc";
      }
      renderTransactionsTable(getFilteredItems());
    });
  });

  document.getElementById("footer-generated-at").textContent = PAYLOAD.generated_at ? "Generated " + PAYLOAD.generated_at : "";
  renderThemeButton();
  renderAll();
})();
