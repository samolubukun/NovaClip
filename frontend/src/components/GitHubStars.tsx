import { useEffect, useState } from "react";
import { Star } from "lucide-react";

const API_URL = "https://api.github.com/repos/samolubukun/NovaClip";
const CACHE_KEY = "nova_github_stars";
const CACHE_MS = 60 * 60 * 1000;

function readCache(): { count: number; at: number } | null {
  try {
    const cached = JSON.parse(localStorage.getItem(CACHE_KEY) ?? "null");
    return typeof cached?.count === "number" ? cached : null;
  } catch {
    return null;
  }
}

export function GitHubStars() {
  const [stars, setStars] = useState<number | null>(() => readCache()?.count ?? null);

  useEffect(() => {
    const cached = readCache();
    if (cached && Date.now() - cached.at < CACHE_MS) return;

    // Unauthenticated requests are rate limited, so keep the last known count on failure.
    fetch(API_URL)
      .then((res) => (res.ok ? res.json() : Promise.reject(new Error(String(res.status)))))
      .then((repo) => {
        const count = repo.stargazers_count;
        if (typeof count !== "number") return;
        setStars(count);
        localStorage.setItem(CACHE_KEY, JSON.stringify({ count, at: Date.now() }));
      })
      .catch(() => {});
  }, []);

  if (stars === null) return null;

  return (
    <span aria-label={`${stars} stars`} style={{ display: "inline-flex", alignItems: "center", gap: "0.2rem" }}>
      <Star size={13} fill="var(--accent)" color="var(--accent)" />
      {stars.toLocaleString("en-US")}
    </span>
  );
}
