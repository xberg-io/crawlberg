// Initializers of released versions that the generated types no longer declare.
// alef writes no overload when the added field has no typed Swift form:
// https://github.com/xberg-io/alef/issues/1566

extension BatchCrawlResult {
    public init(url: String, error: String? = nil) {
        self.init(url: url, result: nil, error: error)
    }
}

extension BatchScrapeResult {
    public init(url: String, error: String? = nil) {
        self.init(url: url, result: nil, error: error)
    }
}
