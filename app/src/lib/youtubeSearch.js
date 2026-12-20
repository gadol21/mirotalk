'use strict';

const axios = require('axios');
const he = require('he');

const MAX_DURATION_SECS = 1800; // 30 minutes
const CACHE_TTL_MS = 10 * 60 * 1000; // 10 minutes
const CACHE_MAX_ENTRIES = 200;

const searchCache = new Map();

/**
 * Parse an ISO 8601 duration string (e.g. "PT3M42S", "PT1H2M3S") into total seconds.
 * Returns null for invalid strings or non-positive durations.
 * @param {string} iso
 * @returns {number|null}
 */
function parseIso8601Duration(iso) {
    if (typeof iso !== 'string') return null;
    const match = iso.trim().match(/^PT(?:(\d+)H)?(?:(\d+)M)?(?:(\d+)S)?$/i);
    if (!match) return null;
    const hours = match[1] ? parseInt(match[1], 10) : 0;
    const minutes = match[2] ? parseInt(match[2], 10) : 0;
    const seconds = match[3] ? parseInt(match[3], 10) : 0;
    const total = hours * 3600 + minutes * 60 + seconds;
    return total > 0 ? total : null;
}

/**
 * Combine YouTube Data API v3 search items with video detail items into normalized results
 * matching the Windows client's `MusicSearchResult` schema.
 * @param {Array} searchItems
 * @param {Array} videoItems
 * @param {number} [maxDurationSecs=MAX_DURATION_SECS]
 * @returns {Array<{id: string, title: string, artist: string|null, duration_secs: number, url: string}>}
 */
function formatSearchResults(searchItems, videoItems, maxDurationSecs = MAX_DURATION_SECS) {
    if (!Array.isArray(searchItems) || searchItems.length === 0) return [];

    const videosById = new Map();
    if (Array.isArray(videoItems)) {
        for (const item of videoItems) {
            if (item && typeof item.id === 'string') {
                videosById.set(item.id, item);
            }
        }
    }

    const results = [];
    const seen = new Set();

    for (const item of searchItems) {
        const videoId = item?.id?.videoId;
        if (typeof videoId !== 'string' || !videoId || seen.has(videoId)) continue;

        const video = videosById.get(videoId);
        const snippet = video?.snippet || item?.snippet || {};

        const liveContent = snippet.liveBroadcastContent;
        if (liveContent === 'live' || liveContent === 'upcoming') continue;

        const liveDetails = video?.liveStreamingDetails;
        if (liveDetails?.actualStartTime && !liveDetails?.actualEndTime) continue;

        const durationSecs = parseIso8601Duration(video?.contentDetails?.duration);
        if (!durationSecs || durationSecs > maxDurationSecs) continue;

        const rawTitle = typeof snippet.title === 'string' ? snippet.title.trim() : '';
        if (!rawTitle) continue;

        const rawArtist = typeof snippet.channelTitle === 'string' ? snippet.channelTitle.trim() : '';

        seen.add(videoId);
        results.push({
            id: videoId,
            title: he.decode(rawTitle),
            artist: rawArtist ? he.decode(rawArtist) : null,
            duration_secs: durationSecs,
            url: `https://www.youtube.com/watch?v=${videoId}`,
        });
    }

    return results;
}

function getCached(key) {
    const entry = searchCache.get(key);
    if (!entry) return null;
    if (Date.now() - entry.at > CACHE_TTL_MS) {
        searchCache.delete(key);
        return null;
    }
    return entry.results;
}

function setCached(key, results) {
    if (searchCache.size >= CACHE_MAX_ENTRIES) {
        const oldestKey = searchCache.keys().next().value;
        if (oldestKey !== undefined) searchCache.delete(oldestKey);
    }
    searchCache.set(key, { at: Date.now(), results });
}

function clearSearchCache() {
    searchCache.clear();
}

/**
 * Search YouTube via the official YouTube Data API v3 with a 10-minute in-memory TTL cache.
 * Costs 100 units for search.list + 1 unit for videos.list (duration/live filtering).
 * @param {string} query
 * @param {string} apiKey
 * @param {{maxResults?: number, timeoutMs?: number}} [options]
 * @returns {Promise<Array>}
 */
async function searchYouTubeApi(query, apiKey, { maxResults = 8, timeoutMs = 8000 } = {}) {
    const trimmed = typeof query === 'string' ? query.trim() : '';
    if (!trimmed) return [];

    const cacheKey = trimmed.toLowerCase();
    const cached = getCached(cacheKey);
    if (cached) return cached;

    const searchResp = await axios.get('https://www.googleapis.com/youtube/v3/search', {
        params: {
            part: 'snippet',
            type: 'video',
            maxResults,
            q: trimmed,
            key: apiKey,
        },
        timeout: timeoutMs,
    });

    const searchItems = Array.isArray(searchResp.data?.items) ? searchResp.data.items : [];
    const videoIds = [
        ...new Set(
            searchItems
                .map((item) => item?.id?.videoId)
                .filter((id) => typeof id === 'string' && id.length > 0)
        ),
    ];

    if (videoIds.length === 0) {
        setCached(cacheKey, []);
        return [];
    }

    const videosResp = await axios.get('https://www.googleapis.com/youtube/v3/videos', {
        params: {
            part: 'contentDetails,snippet,liveStreamingDetails',
            id: videoIds.join(','),
            key: apiKey,
        },
        timeout: timeoutMs,
    });

    const videoItems = Array.isArray(videosResp.data?.items) ? videosResp.data.items : [];
    const results = formatSearchResults(searchItems, videoItems, MAX_DURATION_SECS);
    setCached(cacheKey, results);
    return results;
}

module.exports = {
    MAX_DURATION_SECS,
    parseIso8601Duration,
    formatSearchResults,
    searchYouTubeApi,
    clearSearchCache,
};
