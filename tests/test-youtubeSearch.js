'use strict';

const should = require('should');
const { parseIso8601Duration, formatSearchResults } = require('../app/src/lib/youtubeSearch');

describe('YouTube Data API v3 search helpers', () => {
    describe('parseIso8601Duration', () => {
        it('parses standard hours, minutes, and seconds durations', () => {
            parseIso8601Duration('PT3M42S').should.equal(222);
            parseIso8601Duration('PT1H2M3S').should.equal(3723);
            parseIso8601Duration('PT45S').should.equal(45);
            parseIso8601Duration('PT10M').should.equal(600);
        });

        it('returns null for zero or invalid durations', () => {
            should(parseIso8601Duration('PT0S')).be.null();
            should(parseIso8601Duration('P0D')).be.null();
            should(parseIso8601Duration('')).be.null();
            should(parseIso8601Duration(null)).be.null();
            should(parseIso8601Duration('invalid')).be.null();
        });
    });

    describe('formatSearchResults', () => {
        it('decodes HTML entities, filters live/long/duplicate items, and matches MusicSearchResult shape', () => {
            const searchItems = [
                {
                    id: { videoId: 'dQw4w9WgXcQ' },
                    snippet: { title: 'Rock &amp; Roll', channelTitle: 'Band &quot;One&quot;' },
                },
                {
                    // Duplicate ID should be skipped
                    id: { videoId: 'dQw4w9WgXcQ' },
                    snippet: { title: 'Duplicate', channelTitle: 'Band' },
                },
                {
                    // Active live broadcast -> skipped
                    id: { videoId: 'live1234567' },
                    snippet: { title: 'Live Now', channelTitle: 'Radio', liveBroadcastContent: 'live' },
                },
                {
                    // Ongoing liveStreamingDetails -> skipped
                    id: { videoId: 'live2345678' },
                    snippet: { title: 'Live Stream 2', channelTitle: 'Radio' },
                },
                {
                    // Exceeds 30 min -> skipped
                    id: { videoId: 'long1234567' },
                    snippet: { title: 'Full Concert', channelTitle: 'Hall' },
                },
                {
                    // Missing video details -> skipped
                    id: { videoId: 'miss1234567' },
                    snippet: { title: 'No Details', channelTitle: 'Unknown' },
                },
                {
                    id: { videoId: 'AbC_12-34xy' },
                    snippet: { title: 'Ballad &#39;Acoustic&#39;', channelTitle: 'Karaoke Channel' },
                },
            ];

            const videoItems = [
                {
                    id: 'dQw4w9WgXcQ',
                    snippet: { title: 'Rock &amp; Roll', channelTitle: 'Band &quot;One&quot;' },
                    contentDetails: { duration: 'PT3M33S' },
                },
                {
                    id: 'live1234567',
                    snippet: { title: 'Live Now', channelTitle: 'Radio', liveBroadcastContent: 'live' },
                    contentDetails: { duration: 'PT5M' },
                },
                {
                    id: 'live2345678',
                    snippet: { title: 'Live Stream 2', channelTitle: 'Radio' },
                    contentDetails: { duration: 'PT10M' },
                    liveStreamingDetails: { actualStartTime: '2026-12-19T00:00:00Z' },
                },
                {
                    id: 'long1234567',
                    snippet: { title: 'Full Concert', channelTitle: 'Hall' },
                    contentDetails: { duration: 'PT31M' },
                },
                {
                    id: 'AbC_12-34xy',
                    snippet: { title: 'Ballad &#39;Acoustic&#39;', channelTitle: 'Karaoke Channel' },
                    contentDetails: { duration: 'PT4M15S' },
                },
            ];

            const results = formatSearchResults(searchItems, videoItems);
            results.should.deepEqual([
                {
                    id: 'dQw4w9WgXcQ',
                    title: 'Rock & Roll',
                    artist: 'Band "One"',
                    duration_secs: 213,
                    url: 'https://www.youtube.com/watch?v=dQw4w9WgXcQ',
                },
                {
                    id: 'AbC_12-34xy',
                    title: "Ballad 'Acoustic'",
                    artist: 'Karaoke Channel',
                    duration_secs: 255,
                    url: 'https://www.youtube.com/watch?v=AbC_12-34xy',
                },
            ]);
        });
    });
});
