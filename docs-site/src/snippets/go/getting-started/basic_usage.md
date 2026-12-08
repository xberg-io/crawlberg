<!-- snippet:syntax-only reason="no session yet: needs the packages/go module and its vendored cgo header" -->
```go title="Go"
package main

import (
    "fmt"
    "log"

    crawlberg "github.com/xberg-io/crawlberg/packages/go/v2"
)

func main() {
    // Simplest case: scrape a single page with default settings.
    engine, err := crawlberg.CreateEngine(nil)
    if err != nil {
        log.Fatalf("create engine: %v", err)
    }

    result, err := crawlberg.Scrape(engine, "https://example.com/")
    if err != nil {
        log.Fatalf("scrape: %v", err)
    }
    title := ""
    if result.Metadata.Title != nil {
        title = *result.Metadata.Title
    }
    fmt.Printf("Title: %s\n", title)
    fmt.Printf("Status: %d\n", result.StatusCode)
    fmt.Printf("Links found: %d\n", len(result.Links))

    // Crawl from a seed URL, limited to one hop and a handful of pages.
    config := &crawlberg.CrawlConfig{
        MaxDepth: crawlberg.Ptr(uint(1)),
        MaxPages: crawlberg.Ptr(uint(5)),
    }
    crawlEngine, err := crawlberg.CreateEngine(config)
    if err != nil {
        log.Fatalf("create crawl engine: %v", err)
    }
    crawlResult, err := crawlberg.Crawl(crawlEngine, "https://en.wikipedia.org/wiki/Web_scraping")
    if err != nil {
        log.Fatalf("crawl: %v", err)
    }
    fmt.Printf("Pages crawled: %d\n", len(crawlResult.Pages))
}
```
